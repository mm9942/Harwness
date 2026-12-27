package dev.harw.mobile

import android.content.Context
import android.system.Os
import android.system.OsConstants
import androidx.compose.foundation.horizontalScroll
import androidx.compose.foundation.layout.Arrangement
import androidx.compose.foundation.layout.Box
import androidx.compose.foundation.layout.Column
import androidx.compose.foundation.layout.Row
import androidx.compose.foundation.layout.Spacer
import androidx.compose.foundation.layout.fillMaxSize
import androidx.compose.foundation.layout.fillMaxWidth
import androidx.compose.foundation.layout.heightIn
import androidx.compose.foundation.layout.imePadding
import androidx.compose.foundation.layout.padding
import androidx.compose.foundation.lazy.LazyColumn
import androidx.compose.foundation.lazy.items
import androidx.compose.foundation.lazy.itemsIndexed
import androidx.compose.foundation.lazy.rememberLazyListState
import androidx.compose.foundation.rememberScrollState
import androidx.compose.foundation.text.BasicTextField
import androidx.compose.foundation.text.KeyboardOptions
import androidx.compose.foundation.verticalScroll
import androidx.compose.material.icons.Icons
import androidx.compose.material.icons.automirrored.outlined.Redo
import androidx.compose.material.icons.automirrored.outlined.Undo
import androidx.compose.material.icons.automirrored.outlined.WrapText
import androidx.compose.material3.Button
import androidx.compose.material3.Icon
import androidx.compose.material3.IconButton
import androidx.compose.material3.IconToggleButton
import androidx.compose.material3.LinearProgressIndicator
import androidx.compose.material3.MaterialTheme
import androidx.compose.material3.OutlinedButton
import androidx.compose.material3.OutlinedTextField
import androidx.compose.material3.Text
import androidx.compose.material3.TextButton
import androidx.compose.runtime.Composable
import androidx.compose.runtime.LaunchedEffect
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.remember
import androidx.compose.runtime.setValue
import androidx.compose.ui.Alignment
import androidx.compose.ui.Modifier
import androidx.compose.ui.focus.FocusRequester
import androidx.compose.ui.focus.focusRequester
import androidx.compose.ui.graphics.SolidColor
import androidx.compose.ui.input.key.Key
import androidx.compose.ui.input.key.KeyEventType
import androidx.compose.ui.input.key.key
import androidx.compose.ui.input.key.onPreviewKeyEvent
import androidx.compose.ui.input.key.type
import androidx.compose.ui.res.pluralStringResource
import androidx.compose.ui.res.stringResource
import androidx.compose.ui.semantics.contentDescription
import androidx.compose.ui.semantics.semantics
import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.font.FontFamily
import androidx.compose.ui.text.input.KeyboardCapitalization
import androidx.compose.ui.text.input.TextFieldValue
import androidx.compose.ui.text.style.TextOverflow
import androidx.compose.ui.unit.dp
import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.DataInputStream
import java.io.DataOutputStream
import java.io.File
import java.io.FileOutputStream
import java.io.IOException
import java.nio.file.Files
import java.nio.file.LinkOption.NOFOLLOW_LINKS
import java.nio.file.NoSuchFileException
import java.nio.file.StandardCopyOption.ATOMIC_MOVE
import java.nio.file.StandardCopyOption.REPLACE_EXISTING
import java.nio.file.attribute.BasicFileAttributes
import java.security.SecureRandom
import java.util.UUID
import java.util.concurrent.atomic.AtomicReference
import javax.crypto.Cipher
import javax.crypto.spec.GCMParameterSpec
import javax.crypto.spec.SecretKeySpec
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.SupervisorJob
import kotlinx.coroutines.async
import kotlinx.coroutines.delay
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.KeystoreException
import uniffi.harw_mobile_ffi.MobileCancelEnd
import uniffi.harw_mobile_ffi.MobileExpectedFile
import uniffi.harw_mobile_ffi.MobileFileChange
import uniffi.harw_mobile_ffi.MobileFileChangeResult
import uniffi.harw_mobile_ffi.MobileFileOperation
import uniffi.harw_mobile_ffi.MobileFilePath
import uniffi.harw_mobile_ffi.MobileFileText
import uniffi.harw_mobile_ffi.MobileTargetRule
import uniffi.harw_mobile_ffi.MobileTextChange
import uniffi.harw_mobile_ffi.MobileTextPreview
import uniffi.harw_mobile_ffi.MobileTextRebase
import uniffi.harw_mobile_ffi.MobileTransfer
import uniffi.harw_mobile_ffi.MobileTransferException
import uniffi.harw_mobile_ffi.MobileTransferFailure
import uniffi.harw_mobile_ffi.MobileTransferState
import uniffi.harw_mobile_ffi.MobileUpload
import uniffi.harw_mobile_ffi.MobileUploadFile

// ---- the text ----

/** [end] is the line end behind [text], or empty where a very long line was cut and at the end. */
internal data class CloudEditBlock(val id: Long, val text: String, val end: String)

/** Where the cursor goes after the blocks changed. */
internal data class CloudEditCursor(val block: Long, val offset: Int)

/**
 * A text in blocks of whole lines, so that a phone never lays out all of it at once. The blocks
 * together are always exactly the text. If every line ends with CRLF, the blocks only hold LF.
 */
internal class CloudEditText(text: String) {
    private class Step(val index: Int, val removed: List<CloudEditBlock>, val inserted: List<CloudEditBlock>, val at: Long) {
        val size: Long get() = removed.sumOf { it.text.length.toLong() } + inserted.sumOf { it.text.length.toLong() }
    }

    private val windows = onlyWindowsLines(text)
    private var lastId = 0L
    var blocks: List<CloudEditBlock> = split(if (windows) text.replace("\r\n", "\n") else text, "", null)
        private set
    /** The length in UTF-8, as it will be sent. */
    var bytes: Long = blocks.sumOf { size(it) }
        private set
    private val done = ArrayDeque<Step>()
    private val undone = ArrayDeque<Step>()
    val canUndo: Boolean get() = done.isNotEmpty()
    val canRedo: Boolean get() = undone.isNotEmpty()

    fun text(): String = snapshot()()

    /** Can be called on any thread and always returns the text of now. */
    fun snapshot(): () -> String {
        val now = blocks
        val crlf = windows
        return {
            val joined = buildString(now.sumOf { it.text.length + it.end.length }) { now.forEach { append(it.text).append(it.end) } }
            if (crlf) joined.replace("\n", "\r\n") else joined
        }
    }

    /**
     * Replaces the text of one block. [cursor] is the position in [typed]. Returns a position only
     * if the cursor belongs into another block now.
     */
    fun edit(index: Int, typed: String, cursor: Int = typed.length, now: Long = 0): CloudEditCursor? {
        val old = blocks.getOrNull(index) ?: return null
        val new = if (windows) typed.replace("\r\n", "\n") else typed
        if (new == old.text) return null
        val inserted = if (tooLarge(new)) split(new, old.end, old.id) else listOf(old.copy(text = new))
        replace(index, listOf(old), inserted)
        val last = done.lastOrNull()
        undone.clear()
        if (last != null && last.index == index && now - last.at in 0..TypingMillis && inserted.size == 1 &&
            last.inserted.singleOrNull() == old && last.removed.singleOrNull()?.id == old.id
        ) {
            done.removeLast()
            remember(Step(index, last.removed, inserted, now))
        } else remember(Step(index, listOf(old), inserted, now))
        val at = if (windows) typed.take(cursor.coerceIn(0, typed.length)).replace("\r\n", "\n").length else cursor
        return if (inserted.size == 1) null else cursorIn(inserted, at)
    }

    /** Backspace at the start of a block takes away the line end before it. */
    fun join(index: Int, now: Long = 0): CloudEditCursor? {
        val second = blocks.getOrNull(index) ?: return null
        val first = blocks.getOrNull(index - 1) ?: return null
        val kept = if (first.end.isNotEmpty() || first.text.isEmpty()) first.text
        else first.text.dropLast(if (first.text.length > 1 && Character.isSurrogatePair(first.text[first.text.length - 2], first.text.last())) 2 else 1)
        val whole = kept + second.text
        val inserted = if (tooLarge(whole)) split(whole, second.end, first.id)
        else listOf(CloudEditBlock(first.id, whole, second.end))
        val removed = listOf(first, second)
        replace(index - 1, removed, inserted)
        undone.clear()
        remember(Step(index - 1, removed, inserted, now))
        return cursorIn(inserted, kept.length)
    }

    /** Returns the start of what changed. */
    fun undo(): CloudEditCursor? {
        val step = done.removeLastOrNull() ?: return null
        replace(step.index, step.inserted, step.removed)
        undone.addLast(step)
        return CloudEditCursor(step.removed.first().id, 0)
    }

    fun redo(): CloudEditCursor? {
        val step = undone.removeLastOrNull() ?: return null
        replace(step.index, step.removed, step.inserted)
        done.addLast(step)
        return CloudEditCursor(step.inserted.first().id, 0)
    }

    private fun replace(index: Int, old: List<CloudEditBlock>, new: List<CloudEditBlock>) {
        bytes += new.sumOf { size(it) } - old.sumOf { size(it) }
        blocks = blocks.subList(0, index) + new + blocks.subList(index + old.size, blocks.size)
    }

    private fun remember(step: Step) {
        done.addLast(step)
        var held = done.sumOf { it.size }
        while (done.size > 1 && (done.size > MaxSteps || held > MaxStepChars)) held -= done.removeFirst().size
    }

    private fun size(block: CloudEditBlock): Long {
        val lines = if (windows) block.text.count { it == '\n' } + block.end.length else 0
        return utf8Size(block.text) + block.end.length + lines
    }

    private fun tooLarge(text: String): Boolean =
        text.length > 2 * MaxBlockChars || text.count { it == '\n' } >= 2 * MaxBlockLines

    /** The first piece keeps [first], so that a field on the screen stays the same one. */
    private fun split(text: String, end: String, first: Long?): List<CloudEditBlock> {
        val pieces = mutableListOf<CloudEditBlock>()
        fun add(piece: String, pieceEnd: String) {
            pieces += CloudEditBlock(if (pieces.isEmpty() && first != null) first else ++lastId, piece, pieceEnd)
        }
        var start = 0
        while (true) {
            val limit = minOf(start + MaxBlockChars, text.length)
            var lines = 0
            var cut = -1
            var at = start
            while (at <= limit && at < text.length && lines < MaxBlockLines) {
                if (text[at] == '\n') {
                    cut = at
                    lines++
                }
                at++
            }
            if (limit == text.length && lines < MaxBlockLines) {
                add(text.substring(start), end)
                return pieces
            }
            if (cut >= 0) {
                add(text.substring(start, cut), "\n")
                start = cut + 1
            } else {
                val whole = if (Character.isSurrogatePair(text[limit - 1], text[limit])) limit - 1 else limit
                add(text.substring(start, whole), "")
                start = whole
            }
        }
    }

    private fun cursorIn(blocks: List<CloudEditBlock>, offset: Int): CloudEditCursor {
        var left = offset
        for (block in blocks) {
            if (left <= block.text.length) return CloudEditCursor(block.id, left)
            left -= block.text.length + block.end.length
        }
        return blocks.last().let { CloudEditCursor(it.id, it.text.length) }
    }

    private companion object {
        const val MaxBlockLines = 400
        const val MaxBlockChars = 16 * 1024
        const val TypingMillis = 1000L
        const val MaxSteps = 200
        const val MaxStepChars = 4L * 1024 * 1024

        fun onlyWindowsLines(text: String): Boolean {
            var found = false
            for (at in text.indices) {
                if (text[at] == '\n') {
                    if (at == 0 || text[at - 1] != '\r') return false
                    found = true
                } else if (text[at] == '\r' && text.getOrNull(at + 1) != '\n') return false
            }
            return found
        }

        fun utf8Size(text: String): Long {
            var size = 0L
            for (char in text) size += when {
                char.code < 0x80 -> 1
                char.code < 0x800 -> 2
                // Both halves of a pair together have four bytes.
                char.isSurrogate() -> 2
                else -> 3
            }
            return size
        }
    }
}

/** What is known after the present text was read. */
internal enum class CloudOutcome { Saved, NotSaved, Changed }

internal fun cloudOutcome(base: String, mine: String, now: String): CloudOutcome = when (now) {
    mine -> CloudOutcome.Saved
    base -> CloudOutcome.NotSaved
    else -> CloudOutcome.Changed
}

// ---- unsaved texts on this phone ----

internal data class CloudDraftKey(val owner: String, val source: String, val export: String, val path: String)

/** What was sent and has no known result yet. */
internal sealed interface CloudPending {
    /** [unknown]: the host cannot say what happened, so this may not be sent again. */
    data class Change(val change: MobileFileChange, val unknown: Boolean = false) : CloudPending
    /** [file] is the private file that is uploaded. Without [transfer] it is not known whether it started. */
    data class Upload(val path: String, val create: Boolean, val file: String, val transfer: String?) : CloudPending
}

internal data class CloudDraftHead(val key: CloudDraftKey, val sourceLabel: String, val savedAtMs: Long, val pending: Boolean)

internal data class CloudDraft(
    val key: CloudDraftKey, val sourceLabel: String, val savedAtMs: Long,
    val base: String, val revision: String, val digest: ByteArray?, val text: String, val pending: CloudPending? = null,
)

/** Without a [head] the text cannot be read. It stays until the person removes it. */
internal data class CloudDraftItem(val file: File, val head: CloudDraftHead?)

internal sealed interface CloudDraftLoad {
    data class Found(val draft: CloudDraft) : CloudDraftLoad
    data object Missing : CloudDraftLoad
    data object Unreadable : CloudDraftLoad
}

internal const val CloudDraftKeySlot = "cloud-edit-v1"
private const val CloudDraftDirectory = "cloud-edit-v1"

/**
 * One encrypted file for each unsaved text, below one directory for the owner and one for the
 * source. File names are digests of owner, source, export and path, and each file is bound to
 * its name. The text it started from is a second file, because it does not change while typing.
 */
internal class CloudDraftStore(
    private val root: File, private val key: (create: Boolean) -> ByteArray, private val sync: (File) -> Unit = {},
) {
    constructor(context: Context) : this(
        File(context.applicationContext.noBackupFilesDir, CloudDraftDirectory),
        { create -> draftKey(context.applicationContext, create) }, ::syncDraftDirectory,
    )

    private val epoch = erasures

    /** Runs after everything that was asked for before. It finishes even if the caller goes away. */
    suspend fun <T> run(work: CloudDraftStore.() -> T): T = Writer.async { work(this@CloudDraftStore) }.await()

    /** The same without a caller that waits, for example while the screen closes. */
    fun post(work: CloudDraftStore.() -> Unit, ended: (Boolean) -> Unit) {
        Writer.launch {
            val written = try {
                work(this@CloudDraftStore)
                true
            } catch (_: Exception) {
                false
            }
            ended(written)
        }
    }

    fun load(target: CloudDraftKey): CloudDraftLoad = synchronized(Lock) {
        val file = file(target)
        try {
            val plain = open(file, file.name) ?: return@synchronized CloudDraftLoad.Missing
            val draft = try {
                decode(plain, file)
            } finally {
                plain.fill(0)
            }
            require(draft.key == target)
            CloudDraftLoad.Found(draft)
        } catch (_: Exception) {
            CloudDraftLoad.Unreadable
        }
    }

    /** Returns only after the draft is on the disk. */
    fun save(draft: CloudDraft): Unit = synchronized(Lock) {
        check(epoch == erasures) { "The setup of this device was removed." }
        val file = file(draft.key)
        val directory = requireNotNull(file.parentFile)
        if (!directory.isDirectory) {
            Files.createDirectories(directory.toPath())
            for (above in listOfNotNull(root.parentFile, root, directory.parentFile)) sync(above)
        }
        val base = draft.base.encodeToByteArray(throwOnInvalidSequence = true)
        val origin = File(directory, originName(file, sha256Hex(base)))
        if (!Files.isRegularFile(origin.toPath(), NOFOLLOW_LINKS)) seal(origin, base)
        val plain = encode(draft, sha256Hex(base))
        try {
            seal(file, plain)
        } finally {
            plain.fill(0)
        }
        // The draft names the new one now, so an older one has no use.
        siblings(file).filter { it.name.endsWith(OriginEnd) && it.name != origin.name }.forEach { it.delete() }
        sync(directory)
    }

    /** The private file for an upload. The draft that names it is written with it. */
    fun saveUpload(draft: CloudDraft, name: String, text: ByteArray): File = synchronized(Lock) {
        val file = uploadFile(draft.key, name)
        save(draft)
        try {
            FileOutputStream(file).use { output ->
                output.write(text)
                output.fd.sync()
            }
        } catch (error: Exception) {
            discardAfter(error, file)
            throw error
        }
        sync(requireNotNull(file.parentFile))
        file
    }

    fun deleteUpload(target: CloudDraftKey, name: String) {
        synchronized(Lock) { Files.deleteIfExists(uploadFile(target, name).toPath()) }
    }

    fun delete(target: CloudDraftKey): Unit = synchronized(Lock) { remove(file(target)) }

    /** Only for an [item] of [list] for the same [owner]. */
    fun remove(owner: String, item: CloudDraftItem): Unit = synchronized(Lock) {
        require(item.file.parentFile?.parentFile == directory(owner) && item.file.name.endsWith(DraftEnd))
        remove(item.file)
    }

    private fun remove(file: File) {
        // The draft goes first: without it the rest means nothing.
        val removed = (listOf(file) + siblings(file)).count { Files.deleteIfExists(it.toPath()) }
        if (removed > 0) sync(requireNotNull(file.parentFile))
    }

    /** The newest first. Fails if it is not known which ones there are. */
    fun list(owner: String): List<CloudDraftItem> = synchronized(Lock) {
        val found = filesIn(directory(owner)).flatMap { source ->
            val files = filesIn(source)
            val items = files.filter { it.name.endsWith(DraftEnd) }.map { file ->
                val draft = try {
                    open(file, file.name)?.let { plain ->
                        try {
                            decodeHead(DataInputStream(ByteArrayInputStream(plain)))
                        } finally {
                            plain.fill(0)
                        }
                    }?.takeIf { it.head.key.owner == owner && file(it.head.key) == file }
                } catch (_: Exception) {
                    null
                }
                draft to CloudDraftItem(file, draft?.head)
            }
            // Nothing is removed as long as an unreadable draft could still need it.
            if (items.none { it.second.head == null }) {
                val used = items.mapNotNull { (it.first?.pending as? CloudPending.Upload)?.file }.toSet()
                files.filter { it.name.endsWith(UploadEnd) && it.name.substringAfter('-') !in used }.forEach { it.delete() }
            }
            items.map { it.second }
        }
        found.sortedByDescending { it.head?.savedAtMs ?: Long.MAX_VALUE }
    }

    private fun filesIn(directory: File): List<File> {
        directory.listFiles()?.let { return it.toList() }
        if (!Files.notExists(directory.toPath(), NOFOLLOW_LINKS)) throw IOException()
        return emptyList()
    }

    fun eraseSource(owner: String, source: String): Unit = synchronized(Lock) { erase(directory(owner, source), sync) }

    /** All files of one draft except itself. */
    private fun siblings(file: File): List<File> {
        val start = file.name.removeSuffix(DraftEnd)
        return file.parentFile?.listFiles().orEmpty().filter { it != file && it.name.startsWith(start) }
    }

    private fun directory(owner: String) = File(root, sha256Hex("owner\n$owner".encodeToByteArray()))
    private fun directory(owner: String, source: String) = File(directory(owner), sha256Hex("source\n$source".encodeToByteArray()))
    private fun file(target: CloudDraftKey): File {
        val binding = ByteArrayOutputStream()
        DataOutputStream(binding).use { output ->
            for (part in listOf("harw/android/cloud-edit/v1", target.owner, target.source, target.export, target.path)) output.writeText(part)
        }
        return File(directory(target.owner, target.source), sha256Hex(binding.toByteArray()) + DraftEnd)
    }
    private fun originName(file: File, digest: String) = file.name.removeSuffix(DraftEnd) + "-" + digest + OriginEnd
    private fun uploadFile(target: CloudDraftKey, name: String): File {
        val file = file(target)
        return File(file.parentFile, file.name.removeSuffix(DraftEnd) + "-" + name)
    }

    // ---- one encrypted file ----

    private fun seal(file: File, plain: ByteArray) {
        require(HeaderBytes + plain.size.toLong() + TagBytes <= MaxFileBytes)
        val secret = secret(create = true)
        val (iv, encrypted) = try {
            val cipher = Cipher.getInstance(Transformation)
            cipher.init(Cipher.ENCRYPT_MODE, SecretKeySpec(secret, "AES"))
            check(cipher.iv.size == IvBytes)
            cipher.updateAAD(binding(file.name))
            cipher.iv to cipher.doFinal(plain)
        } finally {
            secret.fill(0)
        }
        val next = File(file.path + ".new")
        try {
            Files.deleteIfExists(next.toPath())
            FileOutputStream(next).use { output ->
                output.write(byteArrayOf(FormatVersion))
                output.write(iv)
                output.write(encrypted)
                output.fd.sync()
            }
            Files.move(next.toPath(), file.toPath(), ATOMIC_MOVE, REPLACE_EXISTING)
        } catch (error: Exception) {
            discardAfter(error, next)
            throw error
        }
    }

    /** Null: there is no such file. */
    private fun open(file: File, name: String): ByteArray? {
        val path = file.toPath()
        val found = try {
            Files.readAttributes(path, BasicFileAttributes::class.java, NOFOLLOW_LINKS)
        } catch (_: NoSuchFileException) {
            return null
        }
        require(found.isRegularFile && found.size() >= HeaderBytes + TagBytes && found.size() <= MaxFileBytes)
        val bytes = Files.readAllBytes(path)
        require(bytes[0] == FormatVersion)
        val secret = secret(create = false)
        try {
            return Cipher.getInstance(Transformation).run {
                init(Cipher.DECRYPT_MODE, SecretKeySpec(secret, "AES"), GCMParameterSpec(TagBytes * 8, bytes, 1, IvBytes))
                updateAAD(binding(name))
                doFinal(bytes, HeaderBytes, bytes.size - HeaderBytes)
            }
        } finally {
            secret.fill(0)
        }
    }

    private fun secret(create: Boolean): ByteArray = key(create).also { check(it.size == KeyBytes) }
    private fun binding(name: String) = "harw/android/cloud-edit/v1\n$name".encodeToByteArray()

    // ---- the content ----

    private class Head(val head: CloudDraftHead, val pending: CloudPending?)

    private fun encode(draft: CloudDraft, origin: String): ByteArray {
        val bytes = ByteArrayOutputStream()
        DataOutputStream(bytes).use { output ->
            output.writeInt(DocumentVersion)
            for (part in listOf(draft.key.owner, draft.key.source, draft.key.export, draft.key.path, draft.sourceLabel)) output.writeText(part)
            output.writeLong(draft.savedAtMs)
            when (val pending = draft.pending) {
                null -> output.writeByte(0)
                is CloudPending.Change -> {
                    output.writeByte(1)
                    output.writeChange(pending.change)
                    output.writeBoolean(pending.unknown)
                }
                is CloudPending.Upload -> {
                    output.writeByte(2)
                    output.writeText(pending.path)
                    output.writeBoolean(pending.create)
                    output.writeText(pending.file)
                    output.writeOptional(pending.transfer?.encodeToByteArray())
                }
            }
            output.writeText(origin)
            output.writeText(draft.revision)
            output.writeOptional(draft.digest)
            output.writeText(draft.text)
        }
        return bytes.toByteArray()
    }

    private fun decodeHead(input: DataInputStream): Head {
        require(input.readInt() == DocumentVersion)
        val key = CloudDraftKey(input.readText(), input.readText(), input.readText(), input.readText())
        val label = input.readText()
        val at = input.readLong()
        val pending = when (input.readByte().toInt()) {
            0 -> null
            1 -> CloudPending.Change(input.readChange(), input.readBoolean())
            2 -> CloudPending.Upload(
                input.readText(), input.readBoolean(), input.readText(), input.readOptional()?.decodeToString(throwOnInvalidSequence = true),
            )
            else -> throw IllegalArgumentException()
        }
        return Head(CloudDraftHead(key, label, at, pending != null), pending)
    }

    private fun decode(plain: ByteArray, file: File): CloudDraft {
        val input = DataInputStream(ByteArrayInputStream(plain))
        val head = decodeHead(input)
        val origin = input.readText()
        require(origin.length == 64 && origin.all { it in '0'..'9' || it in 'a'..'f' })
        val revision = input.readText()
        val digest = input.readOptional()
        val text = input.readText()
        require(input.available() == 0)
        val base = requireNotNull(originName(file, origin).let { open(File(file.parentFile, it), it) })
        require(sha256Hex(base) == origin)
        return CloudDraft(
            head.head.key, head.head.sourceLabel, head.head.savedAtMs, base.decodeToString(throwOnInvalidSequence = true),
            revision, digest, text, head.pending,
        )
    }

    /** Only the two changes that the editor makes. */
    private fun DataOutputStream.writeChange(change: MobileFileChange) {
        writeText(change.changeId)
        writeText(change.target.export)
        writeText(change.target.path)
        when (val expected = change.expected) {
            is MobileExpectedFile.Absent -> writeBoolean(false)
            is MobileExpectedFile.Revision -> {
                writeBoolean(true)
                writeText(expected.revision)
                writeOptional(expected.digest)
            }
        }
        when (val operation = change.operation) {
            is MobileFileOperation.CreateFile -> {
                writeByte(0)
                writeText(operation.text)
            }
            is MobileFileOperation.EditText -> when (val edit = operation.change) {
                is MobileTextChange.Exact -> {
                    writeByte(1)
                    writeText(edit.old)
                    writeText(edit.new)
                    writeBoolean(edit.replaceAll)
                }
                is MobileTextChange.Patch -> {
                    writeByte(2)
                    writeText(edit.text)
                }
                is MobileTextChange.Full -> {
                    writeByte(3)
                    writeText(edit.text)
                }
            }
            else -> throw IllegalArgumentException()
        }
    }

    private fun DataInputStream.readChange(): MobileFileChange {
        val id = readText()
        val target = MobileFilePath(readText(), readText())
        val expected = if (readBoolean()) MobileExpectedFile.Revision(readText(), readOptional()) else MobileExpectedFile.Absent
        val operation = when (readByte().toInt()) {
            0 -> MobileFileOperation.CreateFile(readText())
            1 -> MobileFileOperation.EditText(MobileTextChange.Exact(readText(), readText(), readBoolean()))
            2 -> MobileFileOperation.EditText(MobileTextChange.Patch(readText()))
            3 -> MobileFileOperation.EditText(MobileTextChange.Full(readText()))
            else -> throw IllegalArgumentException()
        }
        return MobileFileChange(id, target, expected, operation)
    }

    private fun DataOutputStream.writeText(value: String) = writeBlock(value.encodeToByteArray(throwOnInvalidSequence = true))
    private fun DataOutputStream.writeBlock(value: ByteArray) {
        writeInt(value.size)
        write(value)
    }
    private fun DataOutputStream.writeOptional(value: ByteArray?) {
        writeBoolean(value != null)
        value?.let { writeBlock(it) }
    }
    private fun DataInputStream.readBlock(): ByteArray {
        val size = readInt()
        require(size in 0..available())
        return ByteArray(size).also { readFully(it) }
    }
    private fun DataInputStream.readText(): String = readBlock().decodeToString(throwOnInvalidSequence = true)
    private fun DataInputStream.readOptional(): ByteArray? = if (readBoolean()) readBlock() else null

    companion object {
        private val Lock = Any()
        /** One after another, so that an older text never replaces a newer one. */
        private val Writer = CoroutineScope(SupervisorJob() + Dispatchers.IO.limitedParallelism(1))
        /** A screen that is still open must not write again after the setup was removed. */
        @Volatile private var erasures = 0
        private const val DraftEnd = ".aes"
        private const val OriginEnd = ".base"
        const val UploadEnd = ".upload"
        private const val Transformation = "AES/GCM/NoPadding"
        private const val FormatVersion: Byte = 1
        private const val DocumentVersion = 1
        private const val KeyBytes = 32
        private const val IvBytes = 12
        private const val TagBytes = 16
        private const val HeaderBytes = 1 + IvBytes
        /** Two texts and some names. */
        private const val MaxFileBytes = 3 * MaxCloudTextBytes

        /** Removes all drafts and their key, also when one of both fails. */
        fun eraseAll(context: Context): Unit = synchronized(Lock) {
            erasures++
            val app = context.applicationContext
            val files = runCatching { erase(File(app.noBackupFilesDir, CloudDraftDirectory), ::syncDraftDirectory) }
            AndroidPlatformKeystore(app).delete(CloudDraftKeySlot)
            files.getOrThrow()
        }

        private fun erase(directory: File, sync: (File) -> Unit) {
            if (Files.notExists(directory.toPath(), NOFOLLOW_LINKS)) return
            directory.deleteRecursively()
            check(Files.notExists(directory.toPath(), NOFOLLOW_LINKS)) { "Unsaved texts could not be removed." }
            directory.parentFile?.let(sync)
        }
    }
}

private fun draftKey(context: Context, create: Boolean): ByteArray {
    val keystore = AndroidPlatformKeystore(context)
    return try {
        keystore.unwrap(CloudDraftKeySlot)
    } catch (missing: KeystoreException.Missing) {
        if (!create) throw missing
        val generated = ByteArray(32).also(SecureRandom()::nextBytes)
        try {
            keystore.wrap(CloudDraftKeySlot, generated.copyOf())
            generated
        } catch (error: Exception) {
            generated.fill(0)
            throw error
        }
    }
}

private fun syncDraftDirectory(directory: File) {
    val opened = Os.open(
        directory.path, OsConstants.O_RDONLY or OsConstants.O_NOFOLLOW or OsConstants.O_CLOEXEC or OsConstants.O_NONBLOCK, 0,
    )
    try {
        check(OsConstants.S_ISDIR(Os.fstat(opened).st_mode))
        Os.fsync(opened)
    } finally {
        Os.close(opened)
    }
}

/** Removes what a failed write left behind. [error] stays the reported one and also names a file that remains. */
internal fun discardAfter(error: Exception, file: File) {
    try {
        Files.deleteIfExists(file.toPath())
    } catch (remains: Exception) {
        error.addSuppressed(remains)
    }
}

// ---- the editor ----

internal sealed interface CloudEditorState {
    /** Reads from the host or compares. */
    data object Loading : CloudEditorState
    data class Failed(val issue: CloudFileIssue) : CloudEditorState
    /** There is a draft that cannot be read. */
    data object Unreadable : CloudEditorState
    data object Editing : CloudEditorState
    data class Review(val preview: MobileTextPreview) : CloudEditorState
    /** [transfer] is set as soon as a large text is uploaded. */
    data class Saving(val transfer: MobileTransfer? = null) : CloudEditorState
    /** Only the identical change may be sent. [reason]: what the last attempt brought. */
    data class Unanswered(val reason: CloudFileIssue) : CloudEditorState
    /** The present text could not be read. */
    data class Unknown(val reason: CloudFileIssue) : CloudEditorState
    /** [theirs] is null if the present file cannot be shown as a text. */
    data class Conflict(
        val theirs: MobileFileText?, val their: MobileTextPreview? = null, val mine: MobileTextPreview? = null,
        val rebase: MobileTextRebase? = null,
    ) : CloudEditorState
    data object Gone : CloudEditorState
}

/** The largest text that fits into one request. */
private const val MaxInlineTextBytes = 512 * 1024
private const val DraftDelayMillis = 1000L

/**
 * One text file of a host. It belongs to the browser and not to the screen. Nothing on the host
 * is ever overwritten without knowing exactly what is there. [place] names a private file for an upload.
 */
internal class CloudFileEditor(
    private val port: CloudFilesSources, private val drafts: CloudDraftStore, private val scope: CoroutineScope,
    private val ownerCurrent: () -> Boolean, private val place: (File) -> String,
    val source: CloudFileSource, val export: CloudFileExport, path: String,
) {
    private class Base(val text: String, val revision: String, val digest: ByteArray?)
    private object Stale

    var path by mutableStateOf(path)
        private set
    val name: String get() = path.substringAfterLast('/')
    var state by mutableStateOf<CloudEditorState>(CloudEditorState.Loading)
        private set
    var blocks by mutableStateOf(emptyList<CloudEditBlock>())
        private set
    var canUndo by mutableStateOf(false)
        private set
    var canRedo by mutableStateOf(false)
        private set
    var cursor by mutableStateOf<CloudEditCursor?>(null)
        private set
    var issue by mutableStateOf<CloudFileIssue?>(null)
        private set
    var failure by mutableStateOf<MobileTransferFailure?>(null)
        private set
    var notice by mutableStateOf<Int?>(null)
        private set
    /** The text could not be written to this phone. */
    var notKept by mutableStateOf(false)
        private set
    /** The proposed name while a copy is saved. */
    var copyName by mutableStateOf<String?>(null)
        private set
    /** There is something that the host does not have for sure. */
    var unsaved by mutableStateOf(false)
        private set

    private var base = Base("", "", null)
    private var text = CloudEditText("")
    private var pending: CloudPending? = null
    /** Null: the draft holds the present text. [Stale]: it does not. Otherwise it is being written. */
    private val writing = AtomicReference<Any?>(null)
    private var closed = false
    private var job: Job? = null
    private var saver: Job? = null
    private val key: CloudDraftKey get() = CloudDraftKey(port.owner, source.id, export.id, path)

    private fun work(block: suspend () -> Unit) {
        if (closed || job?.isActive == true) return
        issue = null
        failure = null
        notice = null
        job = scope.launch {
            try {
                block()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: Exception) {
                issue = error.cloudIssue()
            }
        }
    }

    fun open() = work {
        state = CloudEditorState.Loading
        val target = key
        when (val stored = drafts.run { load(target) }) {
            is CloudDraftLoad.Unreadable -> state = CloudEditorState.Unreadable
            is CloudDraftLoad.Missing -> try {
                val now = current(path) ?: throw CloudFileException(CloudFileIssue.Changed)
                show(now)
                state = CloudEditorState.Editing
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (error: Exception) {
                state = CloudEditorState.Failed(error.cloudIssue())
            }
            is CloudDraftLoad.Found -> {
                val draft = stored.draft
                base = Base(draft.base, draft.revision, draft.digest)
                pending = draft.pending
                unsaved = true
                display(draft.text)
                resume()
            }
        }
    }

    /** What was sent before the app ended is only asked about, never sent as something new. */
    private suspend fun resume() {
        when (val sent = pending) {
            null -> {
                state = CloudEditorState.Editing
                notice = R.string.cloud_edit_draft_restored
            }
            is CloudPending.Change -> if (sent.unknown) look() else state = CloudEditorState.Unanswered(CloudFileIssue.Unanswered)
            is CloudPending.Upload -> {
                val id = sent.transfer
                if (id != null) follow(sent, id) else {
                    // Without its file an upload that may have started cannot go on.
                    forgetUpload(sent)
                    look()
                }
            }
        }
    }

    private suspend fun show(now: MobileFileText) {
        base = Base(now.text, now.revision, now.digest)
        unsaved = false
        display(now.text)
    }

    private suspend fun display(value: String) {
        text = withContext(Dispatchers.Default) { CloudEditText(value) }
        cursor = null
        refresh()
    }

    private fun refresh() {
        blocks = text.blocks
        canUndo = text.canUndo
        canRedo = text.canRedo
    }

    fun edit(index: Int, typed: String, at: Int) = change { text.edit(index, typed, at, System.currentTimeMillis()) }
    fun join(index: Int) = change { text.join(index, System.currentTimeMillis()) }
    fun undo() = change { text.undo() }
    fun redo() = change { text.redo() }

    private fun change(action: () -> CloudEditCursor?) {
        if (closed || state != CloudEditorState.Editing) return
        val before = text.blocks
        val target = action()
        if (text.blocks === before) return
        cursor = target ?: cursor
        refresh()
        unsaved = true
        writing.set(Stale)
        notice = null
        saver?.cancel()
        saver = scope.launch {
            delay(DraftDelayMillis)
            keep()
        }
    }

    fun cursorTaken(taken: CloudEditCursor) {
        if (cursor == taken) cursor = null
    }

    // ---- the draft ----

    private fun draft(): () -> CloudDraft {
        val target = key
        val from = base
        val sent = pending
        val value = text.snapshot()
        return {
            CloudDraft(target, source.label, System.currentTimeMillis(), from.text, from.revision, from.digest, value(), sent)
        }
    }

    /**
     * Writes the present text without waiting for it. Also works while everything else ends.
     * What could not be written is tried again the next time.
     */
    fun keep() {
        saver?.cancel()
        val attempt = Any()
        if (!writing.compareAndSet(Stale, attempt)) return
        val now = draft()
        drafts.post({
            val draft = now()
            if (draft.pending == null && draft.text == draft.base) delete(draft.key) else save(draft)
        }) { written ->
            writing.compareAndSet(attempt, if (written) null else Stale)
            notKept = !written
        }
    }

    /** Waits until the draft with [sent] is on the disk. Otherwise nothing may be sent. */
    private suspend fun store(sent: CloudPending?) {
        saver?.cancel()
        val old = pending
        pending = sent
        val now = draft()
        try {
            drafts.run { save(now()) }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            pending = old
            writing.set(Stale)
            notKept = true
            throw CloudFileException(CloudFileIssue.Storage)
        }
        writing.set(null)
        notKept = false
    }

    /** What was sent has a known end, but the text is not saved. */
    private suspend fun settle() {
        pending = null
        try {
            store(null)
        } catch (_: CloudFileException) {
            // The screen shows that the text is not kept. The old draft only asks about the same change again.
        }
    }

    private suspend fun dropDraft(target: CloudDraftKey) {
        saver?.cancel()
        writing.set(null)
        notKept = try {
            drafts.run { delete(target) }
            false
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            true
        }
    }

    /** Throws the unsaved text away after the person confirmed it. */
    fun discard() = work {
        (pending as? CloudPending.Upload)?.let { sent ->
            sent.transfer?.let { stopTransfer(it) }
        }
        pending = null
        dropDraft(key)
        if (notKept) throw CloudFileException(CloudFileIssue.Storage)
        state = CloudEditorState.Loading
        try {
            show(current(path) ?: throw CloudFileException(CloudFileIssue.Changed))
            state = CloudEditorState.Editing
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Exception) {
            unsaved = false
            state = CloudEditorState.Failed(error.cloudIssue())
        }
    }

    // ---- reading ----

    /**
     * Null: the file is gone. The host gives the same answer for a file that changed while it was
     * read, so the entry itself is asked too.
     */
    private suspend fun current(path: String): MobileFileText? {
        val target = MobileFilePath(export.id, path)
        repeat(2) {
            try {
                return port.text(source.id, target)
            } catch (error: CloudFileException) {
                if (error.issue != CloudFileIssue.Changed) throw error
            }
            try {
                port.stat(source.id, target)
            } catch (error: CloudFileException) {
                if (error.issue == CloudFileIssue.Changed) return null
                throw error
            }
        }
        throw CloudFileException(CloudFileIssue.Changed)
    }

    fun lookAgain() = work { look() }

    /** Reads what is there now and never sends anything. */
    private suspend fun look() {
        state = CloudEditorState.Loading
        val sent = pending
        val copy = when (sent) {
            is CloudPending.Change -> sent.change.target.path.takeIf { sent.change.operation is MobileFileOperation.CreateFile }
            is CloudPending.Upload -> sent.path.takeIf { sent.create }
            null -> null
        }
        val target = copy ?: path
        val now = try {
            current(target)
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Exception) {
            val reason = error.cloudIssue()
            if (reason == CloudFileIssue.NotText || reason == CloudFileIssue.TooLarge) {
                if (copy != null) return copyRefused(CloudFileIssue.Exists, copy)
                settle()
                state = CloudEditorState.Conflict(null)
            } else state = CloudEditorState.Unknown(reason)
            return
        }
        val mine = withContext(Dispatchers.Default) { text.text() }
        if (copy != null) {
            when {
                now == null -> copyRefused(null, copy)
                now.text == mine -> saved(copy, mine, now.revision, now.digest)
                else -> copyRefused(CloudFileIssue.Exists, copy)
            }
            return
        }
        if (now == null) {
            settle()
            state = CloudEditorState.Gone
            return
        }
        when (cloudOutcome(base.text, mine, now.text)) {
            CloudOutcome.Saved -> saved(path, mine, now.revision, now.digest)
            CloudOutcome.NotSaved -> {
                base = Base(now.text, now.revision, now.digest)
                settle()
                state = CloudEditorState.Editing
                notice = R.string.cloud_edit_not_saved
            }
            CloudOutcome.Changed -> {
                settle()
                conflict(now, mine)
            }
        }
    }

    private suspend fun conflict(now: MobileFileText, mine: String) {
        state = try {
            CloudEditorState.Conflict(
                now, port.preview(source.id, base.text, now.text), port.preview(source.id, base.text, mine),
                port.rebase(source.id, base.text, mine, now.text),
            )
        } catch (error: Exception) {
            // Without the comparison a copy is still possible.
            issue = error.cloudIssue()
            CloudEditorState.Conflict(now)
        }
    }

    // ---- saving ----

    /** Shows what would change before anything is sent. */
    fun review() = work { compare() }

    private suspend fun compare() {
        if (state != CloudEditorState.Editing) return
        if (text.bytes > MaxCloudTextBytes) throw CloudFileException(CloudFileIssue.TooLarge)
        val mine = withContext(Dispatchers.Default) { text.text() }
        if (mine == base.text) {
            unsaved = false
            dropDraft(key)
            notice = R.string.cloud_edit_nothing_changed
            return
        }
        checkedBytes(mine)
        state = CloudEditorState.Loading
        state = try {
            CloudEditorState.Review(port.preview(source.id, base.text, mine))
        } catch (error: Exception) {
            state = CloudEditorState.Editing
            throw error
        }
    }

    /** Half a character cannot be sent. */
    private suspend fun checkedBytes(value: String): ByteArray = withContext(Dispatchers.Default) {
        try {
            value.encodeToByteArray(throwOnInvalidSequence = true)
        } catch (_: java.nio.charset.CharacterCodingException) {
            throw CloudFileException(CloudFileIssue.Invalid)
        }
    }

    fun save() = work {
        if (state !is CloudEditorState.Review) return@work
        begin(CloudEditorState.Editing) {
            val mine = withContext(Dispatchers.Default) { text.text() }
            val target = MobileFilePath(export.id, path)
            val smallest = try {
                port.smallest(source.id, base.text, mine)
            } catch (error: CloudFileException) {
                if (error.issue != CloudFileIssue.TooLarge) throw error
                null
            }
            if (smallest == null) {
                upload(CloudPending.Upload(path, create = false, uploadName(), null), MobileTargetRule.Replace(base.revision, base.digest), checkedBytes(mine))
            } else {
                sendNew(
                    MobileFileChange(
                        port.newChangeId(source.id), target, MobileExpectedFile.Revision(base.revision, base.digest),
                        MobileFileOperation.EditText(smallest),
                    ),
                )
            }
        }
    }

    /** Until something was sent every failure leads back to [before] with the whole text. */
    private suspend fun begin(before: CloudEditorState, block: suspend () -> Unit) {
        state = CloudEditorState.Saving()
        try {
            block()
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Exception) {
            if (pending != null) settle()
            state = before
            throw error
        }
    }

    private suspend fun sendNew(change: MobileFileChange) {
        store(CloudPending.Change(change))
        send(change, again = false)
    }

    /** Asks about the same change with the same ID. */
    fun checkAgain() = work {
        val sent = pending as? CloudPending.Change ?: return@work
        if (state !is CloudEditorState.Unanswered || sent.unknown) return@work
        state = CloudEditorState.Saving()
        send(sent.change, again = true)
    }

    private suspend fun send(change: MobileFileChange, again: Boolean) {
        if (closed || !ownerCurrent()) {
            state = CloudEditorState.Unanswered(CloudFileIssue.Revoked)
            return
        }
        val result = try {
            port.change(source.id, change)
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (error: Exception) {
            refused(change, error.cloudIssue(), again)
            return
        }
        accepted(change, result)
    }

    private suspend fun accepted(change: MobileFileChange, result: MobileFileChangeResult) {
        val revision = result.revision
        val digest = result.digest
        // Without both it is not known what the next change has to expect.
        if (revision == null || digest == null) return look()
        val mine = withContext(Dispatchers.Default) { text.text() }
        saved(change.target.path, mine, revision, digest)
    }

    private suspend fun refused(change: MobileFileChange, reason: CloudFileIssue, again: Boolean) {
        val copy = change.target.path.takeIf { change.operation is MobileFileOperation.CreateFile }
        when {
            reason == CloudFileIssue.Unanswered || (again && !cloudAnswersRepeat(reason)) ->
                state = CloudEditorState.Unanswered(reason)
            reason == CloudFileIssue.OutcomeUnknown || reason == CloudFileIssue.Conflict -> {
                val sent = CloudPending.Change(change, unknown = true)
                try {
                    store(sent)
                } catch (_: CloudFileException) {
                    pending = sent
                }
                look()
            }
            copy != null -> copyRefused(reason, copy)
            reason == CloudFileIssue.Changed || reason == CloudFileIssue.Reload -> look()
            else -> {
                settle()
                state = CloudEditorState.Editing
                issue = reason
            }
        }
    }

    /** The host has exactly [mine] at [at]. */
    private suspend fun saved(at: String, mine: String, revision: String, digest: ByteArray?) {
        val old = key
        pending = null
        path = at
        base = Base(mine, revision, digest)
        unsaved = false
        copyName = null
        dropDraft(old)
        state = CloudEditorState.Editing
        notice = R.string.cloud_edit_saved
    }

    // ---- a changed file and copies ----

    /** Only takes over the text. It is saved like every other change, after another look at it. */
    fun applyToNew() = work {
        val shown = state as? CloudEditorState.Conflict ?: return@work
        val merged = shown.rebase as? MobileTextRebase.Merged ?: return@work
        val theirs = shown.theirs ?: return@work
        base = Base(theirs.text, theirs.revision, theirs.digest)
        display(merged.text)
        settle()
        state = CloudEditorState.Editing
        compare()
    }

    fun nameCopy() {
        if (state is CloudEditorState.Conflict || state == CloudEditorState.Gone) copyName = cloudNumberedName(name, 2)
    }

    fun cancelCopy() {
        copyName = null
    }

    fun saveCopy(wanted: String) = work {
        val before = state
        if (before !is CloudEditorState.Conflict && before != CloudEditorState.Gone) return@work
        val exact = cloudRemoteName(wanted) ?: throw CloudFileException(CloudFileIssue.Invalid)
        begin(before) {
            val mine = withContext(Dispatchers.Default) { text.text() }
            val bytes = checkedBytes(mine)
            if (bytes.size > MaxCloudTextBytes) throw CloudFileException(CloudFileIssue.TooLarge)
            copyName = null
            val target = cloudPath(cloudParentPath(path), exact)
            if (bytes.size > MaxInlineTextBytes) {
                upload(CloudPending.Upload(target, create = true, uploadName(), null), MobileTargetRule.NewOnly, bytes)
            } else {
                sendNew(
                    MobileFileChange(
                        port.newChangeId(source.id), MobileFilePath(export.id, target), MobileExpectedFile.Absent,
                        MobileFileOperation.CreateFile(mine),
                    ),
                )
            }
        }
    }

    /** Leads back to where the copy was started. [reason] is null if it simply does not exist. */
    private suspend fun copyRefused(reason: CloudFileIssue?, tried: String) {
        settle()
        look()
        val possible = state is CloudEditorState.Conflict || state == CloudEditorState.Gone
        if (reason == CloudFileIssue.Exists && possible) copyName = nextName(tried.substringAfterLast('/'))
        if (reason == null) notice = R.string.cloud_edit_not_saved else issue = reason
    }

    private fun nextName(tried: String): String {
        val number = (2..1000).firstOrNull { cloudNumberedName(name, it) == tried }
        return cloudNumberedName(name, (number ?: 1) + 1)
    }

    // ---- large texts ----

    private fun uploadName() = UUID.randomUUID().toString() + CloudDraftStore.UploadEnd

    private suspend fun upload(sent: CloudPending.Upload, rule: MobileTargetRule, bytes: ByteArray) {
        saver?.cancel()
        pending = sent
        val now = draft()
        val file = try {
            drafts.run { saveUpload(now(), sent.file, bytes) }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            throw CloudFileException(CloudFileIssue.Storage)
        }
        writing.set(null)
        // The ID must not get lost, because only it tells what became of the upload.
        val started = withContext(NonCancellable) {
            val known = try {
                if (closed || !ownerCurrent()) throw CloudFileException(CloudFileIssue.Revoked)
                val id = port.transfers.upload(
                    MobileUpload(
                        source.id, cloudDisplayName(sent.path.substringAfterLast('/')), emptyList(),
                        listOf(
                            MobileUploadFile(
                                CloudPlace.Document(place(file)).encode(), MobileFilePath(export.id, sent.path), rule,
                            ),
                        ),
                    ),
                )
                sent.copy(transfer = id)
            } catch (error: Exception) {
                forgetUpload(sent)
                throw error
            }
            try {
                store(known)
            } catch (_: CloudFileException) {
                pending = known
            }
            known
        }
        follow(started, requireNotNull(started.transfer))
    }

    private suspend fun follow(sent: CloudPending.Upload, id: String) {
        state = CloudEditorState.Saving()
        val last = port.transfers.status.first { status ->
            val now = status.transfers.firstOrNull { it.id == id }
            state = CloudEditorState.Saving(now)
            // An unknown list says nothing about this upload.
            status.loaded && (now == null || now.ended())
        }.transfers.firstOrNull { it.id == id }
        val failed = (last?.state as? MobileTransferState.Failed)?.reason
        val mayExist = last != null && stopTransfer(id)
        forgetUpload(sent)
        when {
            failed == null || mayExist || failed == MobileTransferFailure.OUTCOME_UNKNOWN ||
                failed == MobileTransferFailure.TARGET_CHANGED || failed == MobileTransferFailure.CONFLICT ||
                failed == MobileTransferFailure.EXISTS -> look()
            else -> {
                if (sent.create) copyRefused(null, sent.path) else {
                    settle()
                    state = CloudEditorState.Editing
                }
                failure = failed
            }
        }
    }

    /** Ends an upload. [follow] then sees that it is gone and looks at the file. */
    fun stopUpload() {
        val id = (pending as? CloudPending.Upload)?.transfer ?: return
        if (closed || !ownerCurrent()) return
        scope.launch { stopTransfer(id) }
    }

    /** Returns whether the new text may be on the host all the same. */
    private suspend fun stopTransfer(id: String): Boolean {
        if (closed || !ownerCurrent()) return true
        return try {
            port.transfers.cancel(id) == MobileCancelEnd.MAY_EXIST
        } catch (_: MobileTransferException) {
            // It is gone already, or the list still shows it.
            true
        }
    }

    private suspend fun forgetUpload(sent: CloudPending.Upload) {
        val target = key
        try {
            drafts.run { deleteUpload(target, sent.file) }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            // The next list of drafts removes it.
        }
    }

    // ---- leaving ----

    /** False: the editor can be closed. */
    fun back(): Boolean = when {
        copyName != null -> {
            copyName = null
            true
        }
        state is CloudEditorState.Review || state is CloudEditorState.Conflict || state == CloudEditorState.Gone -> {
            state = CloudEditorState.Editing
            true
        }
        else -> false
    }

    /** What was sent stays in the draft, and the next time the editor asks what became of it. */
    fun close() {
        if (closed) return
        keep()
        closed = true
        job?.cancel()
    }
}

// ---- the screen ----

/** Everything of one open text. The buttons are at the bottom, where a thumb reaches them. */
@Composable
internal fun CloudFileEditorPane(editor: CloudFileEditor, onBack: () -> Unit) {
    val state = editor.state
    var wrap by remember(editor) { mutableStateOf(true) }
    var discard by remember(editor) { mutableStateOf(false) }
    Column(Modifier.fillMaxSize().imePadding()) {
        HarwHeader(title = cloudDisplayName(editor.name), onBack = onBack) {
            if (state == CloudEditorState.Editing) {
                IconButton(onClick = editor::undo, enabled = editor.canUndo) {
                    Icon(Icons.AutoMirrored.Outlined.Undo, stringResource(R.string.cloud_edit_undo))
                }
                IconButton(onClick = editor::redo, enabled = editor.canRedo) {
                    Icon(Icons.AutoMirrored.Outlined.Redo, stringResource(R.string.cloud_edit_redo))
                }
                IconToggleButton(checked = wrap, onCheckedChange = { wrap = it }) {
                    Icon(Icons.AutoMirrored.Outlined.WrapText, stringResource(R.string.cloud_edit_wrap))
                }
            }
        }
        Column(Modifier.padding(horizontal = pageInset), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            Text(
                cloudDisplayName(editor.source.label), style = MaterialTheme.typography.labelMedium,
                maxLines = 1, overflow = TextOverflow.Ellipsis,
            )
            editor.issue?.let { Text(stringResource(it.message), color = MaterialTheme.colorScheme.error) }
            editor.failure?.let { Text(stringResource(it.text), color = MaterialTheme.colorScheme.error) }
            editor.notice?.let { Text(stringResource(it)) }
            if (editor.notKept) Text(stringResource(R.string.cloud_edit_not_kept), color = MaterialTheme.colorScheme.error)
        }
        when (state) {
            is CloudEditorState.Loading -> CloudEditorWait(R.string.cloud_edit_reading)
            is CloudEditorState.Failed -> CloudEditorMessage(stringResource(state.issue.message)) {
                Button(onClick = editor::open) { Text(stringResource(R.string.cloud_files_refresh)) }
            }
            is CloudEditorState.Unreadable -> CloudEditorMessage(stringResource(R.string.cloud_edit_draft_unreadable)) {
                OutlinedButton(onClick = { discard = true }) { Text(stringResource(R.string.cloud_edit_discard)) }
            }
            is CloudEditorState.Editing -> {
                CloudEditorText(editor, wrap, Modifier.weight(1f))
                CloudEditorButtons {
                    if (editor.unsaved) TextButton(onClick = { discard = true }) { Text(stringResource(R.string.cloud_edit_discard)) }
                    Button(onClick = editor::review, enabled = editor.unsaved) { Text(stringResource(R.string.cloud_edit_save)) }
                }
            }
            is CloudEditorState.Review -> {
                Text(
                    stringResource(R.string.cloud_edit_review), Modifier.padding(horizontal = pageInset, vertical = 8.dp),
                    style = MaterialTheme.typography.titleMedium,
                )
                CloudEditorChanges(state.preview, Modifier.weight(1f))
                CloudEditorButtons {
                    TextButton(onClick = onBack) { Text(stringResource(R.string.cloud_edit_keep_editing)) }
                    Button(onClick = editor::save) { Text(stringResource(R.string.cloud_edit_save_now)) }
                }
            }
            is CloudEditorState.Saving -> {
                CloudEditorWait(R.string.cloud_edit_saving)
                state.transfer?.let { CloudTransferLines(it, Modifier.padding(horizontal = pageInset)) }
                if (state.transfer != null) CloudEditorButtons {
                    TextButton(onClick = editor::stopUpload) { Text(stringResource(R.string.cloud_transfer_cancel)) }
                }
            }
            is CloudEditorState.Unanswered -> CloudEditorMessage(stringResource(R.string.cloud_edit_unanswered)) {
                if (state.reason != CloudFileIssue.Unanswered) Text(stringResource(state.reason.message))
                Button(onClick = editor::checkAgain) { Text(stringResource(R.string.cloud_edit_check_again)) }
                TextButton(onClick = { discard = true }) { Text(stringResource(R.string.cloud_edit_discard)) }
            }
            is CloudEditorState.Unknown -> CloudEditorMessage(stringResource(R.string.cloud_edit_outcome_unknown)) {
                Text(stringResource(state.reason.message))
                Button(onClick = editor::lookAgain) { Text(stringResource(R.string.cloud_edit_look_again)) }
                TextButton(onClick = { discard = true }) { Text(stringResource(R.string.cloud_edit_discard)) }
            }
            is CloudEditorState.Conflict -> CloudEditorConflict(editor, state, Modifier.weight(1f), onBack)
            is CloudEditorState.Gone -> CloudEditorMessage(stringResource(R.string.cloud_edit_gone)) {
                Button(onClick = editor::nameCopy) { Text(stringResource(R.string.cloud_edit_save_copy)) }
                TextButton(onClick = onBack) { Text(stringResource(R.string.cloud_edit_keep_editing)) }
            }
        }
    }
    if (discard) HarwAlertDialog(
        onDismissRequest = { discard = false },
        title = { Text(stringResource(R.string.cloud_edit_discard_title)) },
        text = {
            val open = state is CloudEditorState.Unanswered || state is CloudEditorState.Unknown
            Text(stringResource(if (open) R.string.cloud_edit_discard_open else R.string.cloud_edit_discard_body))
        },
        confirmButton = {
            TextButton(onClick = { discard = false; editor.discard() }) { Text(stringResource(R.string.cloud_edit_discard)) }
        },
        dismissButton = { TextButton(onClick = { discard = false }) { Text(stringResource(R.string.cloud_files_cancel)) } },
    )
    editor.copyName?.let { proposed ->
        CloudNameDialog(
            R.string.cloud_edit_save_copy, R.string.cloud_edit_save_now, proposed, editor.issue?.message, editor::cancelCopy, editor::saveCopy,
        )
    }
}

/** Asks for a name that the host accepts. [problem] says why the last one did not work. */
@Composable
internal fun CloudNameDialog(
    title: Int, action: Int, proposed: String, problem: Int?, onDismiss: () -> Unit, onName: (String) -> Unit,
) {
    var name by remember(proposed) { mutableStateOf(proposed) }
    val usable = cloudRemoteName(name) != null
    HarwAlertDialog(
        onDismissRequest = onDismiss,
        title = { Text(stringResource(title)) },
        text = {
            Column(verticalArrangement = Arrangement.spacedBy(8.dp)) {
                problem?.let { Text(stringResource(it)) }
                OutlinedTextField(
                    value = name, onValueChange = { name = it }, singleLine = true, isError = name.isNotEmpty() && !usable,
                    label = { Text(stringResource(R.string.cloud_edit_name)) },
                    keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.None, autoCorrectEnabled = false),
                    supportingText = if (name.isNotEmpty() && !usable) ({ Text(stringResource(R.string.cloud_edit_name_invalid)) }) else null,
                )
            }
        },
        confirmButton = { TextButton(onClick = { onName(name) }, enabled = usable) { Text(stringResource(action)) } },
        dismissButton = { TextButton(onClick = onDismiss) { Text(stringResource(R.string.cloud_files_cancel)) } },
    )
}

@Composable
private fun CloudEditorWait(text: Int) {
    LinearProgressIndicator(Modifier.fillMaxWidth().padding(top = 8.dp))
    Text(stringResource(text), Modifier.padding(horizontal = pageInset, vertical = 16.dp))
}

@Composable
private fun CloudEditorMessage(text: String, actions: @Composable () -> Unit) {
    Column(
        Modifier.fillMaxWidth().verticalScroll(rememberScrollState()).padding(horizontal = pageInset, vertical = 16.dp),
        verticalArrangement = Arrangement.spacedBy(12.dp),
    ) {
        Text(text)
        actions()
    }
}

@Composable
private fun CloudEditorButtons(content: @Composable () -> Unit) {
    Row(
        Modifier.fillMaxWidth().padding(horizontal = pageInset, vertical = 8.dp),
        horizontalArrangement = Arrangement.spacedBy(8.dp, Alignment.End), verticalAlignment = Alignment.CenterVertically,
    ) { content() }
}

@Composable
private fun CloudEditorConflict(
    editor: CloudFileEditor, state: CloudEditorState.Conflict, modifier: Modifier, onBack: () -> Unit,
) {
    val rebase = state.rebase
    Column(modifier.fillMaxWidth()) {
        Text(stringResource(R.string.cloud_edit_conflict), Modifier.padding(horizontal = pageInset, vertical = 8.dp))
        if (state.theirs == null) {
            Text(stringResource(R.string.cloud_edit_conflict_no_text), Modifier.padding(horizontal = pageInset))
        }
        if (rebase is MobileTextRebase.Conflicts) {
            val count = rebase.count.coerceAtMost(Int.MAX_VALUE.toULong()).toInt()
            Text(
                pluralStringResource(R.plurals.cloud_edit_conflict_places, count, count, rebase.firstLine.toLong()),
                Modifier.padding(horizontal = pageInset, vertical = 4.dp),
            )
        }
        var mine by remember(state) { mutableStateOf(false) }
        val shown = if (mine) state.mine else state.their
        if (state.their != null && state.mine != null) Row(Modifier.padding(horizontal = 8.dp)) {
            for (own in listOf(false, true)) TextButton(onClick = { mine = own }, enabled = mine != own) {
                Text(stringResource(if (own) R.string.cloud_edit_my_changes else R.string.cloud_edit_their_changes))
            }
        }
        if (shown != null) CloudEditorChanges(shown, Modifier.weight(1f)) else Spacer(Modifier.weight(1f))
        Column(Modifier.fillMaxWidth().padding(horizontal = pageInset, vertical = 8.dp), verticalArrangement = Arrangement.spacedBy(4.dp)) {
            if (rebase is MobileTextRebase.Merged) Button(onClick = editor::applyToNew, modifier = Modifier.fillMaxWidth()) {
                Text(stringResource(R.string.cloud_edit_apply_to_new))
            }
            if (rebase == null) TextButton(onClick = editor::lookAgain, modifier = Modifier.fillMaxWidth()) {
                Text(stringResource(R.string.cloud_edit_look_again))
            }
            OutlinedButton(onClick = editor::nameCopy, modifier = Modifier.fillMaxWidth()) {
                Text(stringResource(R.string.cloud_edit_save_copy))
            }
            TextButton(onClick = onBack, modifier = Modifier.fillMaxWidth()) { Text(stringResource(R.string.cloud_edit_keep_editing)) }
        }
    }
}

/** The signs at the start of each line say the same as the colours. */
@Composable
private fun CloudEditorChanges(preview: MobileTextPreview, modifier: Modifier) {
    val lines = remember(preview) { preview.diff.removeSuffix("\n").split('\n') }
    Column(modifier.fillMaxWidth()) {
        Text(
            stringResource(R.string.cloud_edit_change_counts, preview.added.toLong(), preview.removed.toLong()),
            Modifier.padding(horizontal = pageInset, vertical = 4.dp), style = MaterialTheme.typography.labelLarge,
        )
        if (preview.shortened) {
            Text(stringResource(R.string.cloud_edit_change_shortened), Modifier.padding(horizontal = pageInset), style = MaterialTheme.typography.bodySmall)
        }
        LazyColumn(Modifier.weight(1f).fillMaxWidth().padding(horizontal = pageInset)) {
            items(lines) { line ->
                Text(
                    line, fontFamily = FontFamily.Monospace, style = MaterialTheme.typography.bodySmall,
                    color = when {
                        line.startsWith("+") -> MaterialTheme.colorScheme.primary
                        line.startsWith("-") -> MaterialTheme.colorScheme.error
                        else -> MaterialTheme.colorScheme.onSurfaceVariant
                    },
                )
            }
        }
    }
}

@Composable
private fun CloudEditorText(editor: CloudFileEditor, wrap: Boolean, modifier: Modifier) {
    val list = rememberLazyListState()
    val blocks = editor.blocks
    val cursor = editor.cursor
    LaunchedEffect(cursor) {
        val at = blocks.indexOfFirst { it.id == cursor?.block }
        if (at >= 0 && list.layoutInfo.visibleItemsInfo.none { it.index == at }) list.scrollToItem(at)
    }
    LazyColumn(modifier.fillMaxWidth().padding(horizontal = pageInset), state = list) {
        itemsIndexed(blocks, key = { _, block -> block.id }) { index, block ->
            CloudEditorBlock(editor, index, block, wrap)
        }
    }
}

@Composable
private fun CloudEditorBlock(editor: CloudFileEditor, index: Int, block: CloudEditBlock, wrap: Boolean) {
    var typed by remember(block.id) { mutableStateOf(TextFieldValue(block.text)) }
    // The text also changes by undo, by a split and by a line end that was pasted.
    val shown = if (typed.text == block.text) typed
    else TextFieldValue(block.text, TextRange(typed.selection.start.coerceIn(0, block.text.length)))
    val focus = remember(block.id) { FocusRequester() }
    val cursor = editor.cursor?.takeIf { it.block == block.id }
    LaunchedEffect(cursor) {
        if (cursor == null) return@LaunchedEffect
        typed = TextFieldValue(block.text, TextRange(cursor.offset.coerceIn(0, block.text.length)))
        focus.requestFocus()
        editor.cursorTaken(cursor)
    }
    val label = stringResource(R.string.cloud_edit_field, index + 1)
    val frame = Modifier.fillMaxWidth()
    Box(if (wrap) frame else frame.horizontalScroll(rememberScrollState())) {
        BasicTextField(
            value = shown,
            onValueChange = { new ->
                typed = new
                editor.edit(index, new.text, new.selection.start)
            },
            modifier = (if (wrap) Modifier.fillMaxWidth() else Modifier)
                .heightIn(min = 24.dp)
                .focusRequester(focus)
                .semantics { contentDescription = label }
                .onPreviewKeyEvent { event ->
                    val start = shown.selection.collapsed && shown.selection.start == 0
                    if (index > 0 && start && event.key == Key.Backspace) {
                        if (event.type == KeyEventType.KeyDown) editor.join(index)
                        true
                    } else false
                },
            textStyle = MaterialTheme.typography.bodyMedium.copy(
                fontFamily = FontFamily.Monospace, color = MaterialTheme.colorScheme.onSurface,
            ),
            keyboardOptions = KeyboardOptions(capitalization = KeyboardCapitalization.None, autoCorrectEnabled = false),
            cursorBrush = SolidColor(MaterialTheme.colorScheme.primary),
        )
    }
}
