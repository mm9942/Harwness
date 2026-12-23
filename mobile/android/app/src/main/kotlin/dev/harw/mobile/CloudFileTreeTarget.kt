package dev.harw.mobile

import android.content.Context
import android.net.Uri
import android.os.ParcelFileDescriptor
import android.provider.DocumentsContract
import android.system.ErrnoException
import android.system.OsConstants
import com.google.gson.JsonArray
import com.google.gson.JsonElement
import com.google.gson.JsonObject
import com.google.gson.JsonParser
import java.io.Closeable
import java.io.FileNotFoundException
import java.io.FileOutputStream
import java.io.InputStream
import java.io.SyncFailedException
import java.security.MessageDigest
import java.util.Locale
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobileLocalRule
import uniffi.harw_mobile_ffi.TransferFileException
import uniffi.harw_mobile_ffi.TransferFiles
import uniffi.harw_mobile_ffi.TransferSink
import uniffi.harw_mobile_ffi.TransferSource

internal class CloudFileTreeTarget(
    private val app: Context,
    private val tree: Uri,
    private val current: () -> Boolean,
) {
    val root: Uri = DocumentsContract.buildDocumentUriUsingTree(tree, DocumentsContract.getTreeDocumentId(tree))
    private val resolver get() = app.contentResolver

    suspend fun directory(parent: Uri, name: String): Uri = withContext(Dispatchers.IO) {
        create(parent, DocumentsContract.Document.MIME_TYPE_DIR, name)
    }

    suspend fun save(parent: Uri, name: String, local: CloudFileHandoff.Reservation) = withContext(Dispatchers.IO) {
        val document = create(parent, cloudViewerMime(name) ?: "application/octet-stream", name)
        var complete = false
        try {
            val task = currentCoroutineContext()
            local.ready.inputStream().use { input ->
                val stream = resolver.openOutputStream(document, "wt") ?: throw CloudFileException(CloudFileIssue.Storage)
                stream.use { output ->
                    val written = copyChatFile(input, output, local.size) {
                        task.ensureActive()
                        if (!current() || !CloudFileHandoff.current(local)) throw CloudFileException(CloudFileIssue.Revoked)
                    }
                    if (written != local.size) throw CloudFileException(CloudFileIssue.Storage)
                }
            }
            complete = true
        } finally {
            if (!complete) withContext(NonCancellable) {
                runCatching { DocumentsContract.deleteDocument(resolver, document) }
            }
        }
    }

    private fun create(parent: Uri, mime: String, name: String): Uri {
        if (!current()) throw CloudFileException(CloudFileIssue.Revoked)
        return DocumentsContract.createDocument(resolver, parent, mime, name)
            ?: throw CloudFileException(CloudFileIssue.Storage)
    }
}

// ---- places of the transfers ----

private const val MaxLocalNameBytes = 200
private const val MaxExtensionLength = 16
private const val ListingMillis = 10_000L
private const val FileBufferBytes = 64 * 1024
private const val MaxReadBytes = 1024 * 1024
private const val PlainMime = "application/octet-stream"

/** Where a transfer reads or writes on this device. The text of [encode] is stored with the transfer. */
internal sealed interface CloudPlace {
    /** One document. [fresh]: the system picker had just created it, so it was empty. */
    data class Document(val uri: String, val fresh: Boolean = false) : CloudPlace

    /** A file or folder below a folder that the person chose. Missing parents are created. */
    data class InTree(val tree: String, val path: List<String>) : CloudPlace

    /** A private file of [CloudFileHandoff.reserveSealed]. It does not survive the process. */
    data class View(val id: String) : CloudPlace

    fun encode(): String = JsonObject().also { json ->
        when (this) {
            is Document -> {
                json.addProperty("document", uri)
                json.addProperty("fresh", fresh)
            }
            is InTree -> {
                json.addProperty("tree", tree)
                json.add("path", JsonArray().also { list -> path.forEach { list.add(it) } })
            }
            is View -> json.addProperty("view", id)
        }
    }.toString()

    companion object {
        fun parse(text: String): CloudPlace {
            val json = try {
                JsonParser.parseString(text) as? JsonObject
            } catch (_: RuntimeException) {
                null
            } ?: throw TransferFileException.Failed()
            val place = when (json.keySet()) {
                setOf("document", "fresh") -> json.text("document")?.let { uri ->
                    json.get("fresh").takeIf { it.isJsonPrimitive && it.asJsonPrimitive.isBoolean }
                        ?.let { Document(uri, it.asBoolean) }
                }
                setOf("tree", "path") -> json.text("tree")?.let { tree ->
                    val path = (json.get("path") as? JsonArray)?.map { it.text() }.orEmpty()
                    if (path.isEmpty() || path.any { !validSegment(it) }) null else InTree(tree, path.filterNotNull())
                }
                setOf("view") -> json.text("view")?.let(::View)
                else -> null
            }
            return place ?: throw TransferFileException.Failed()
        }

        private fun JsonObject.text(name: String): String? = get(name)?.text()?.takeIf { it.isNotEmpty() }

        private fun JsonElement.text(): String? =
            if (isJsonPrimitive && asJsonPrimitive.isString) asString else null

        private fun validSegment(segment: String?) =
            !segment.isNullOrEmpty() && segment != "." && segment != ".." && '/' !in segment
    }
}

/** `.pdf` of `report.pdf`, or nothing if the end does not look like an extension. */
private fun cloudNameExtension(name: String): String {
    val dot = name.lastIndexOf('.')
    if (dot < 1 || name.length - dot - 1 !in 1..MaxExtensionLength) return ""
    val extension = name.substring(dot)
    return if (extension.drop(1).all { it in 'a'..'z' || it in 'A'..'Z' || it in '0'..'9' }) extension else ""
}

private fun String.utf8Prefix(limit: Int): String {
    var bytes = 0
    var end = 0
    while (end < length) {
        val code = codePointAt(end)
        bytes += when {
            code < 0x80 -> 1
            code < 0x800 -> 2
            code < 0x10000 -> 3
            else -> 4
        }
        if (bytes > limit) break
        end += Character.charCount(code)
    }
    return substring(0, end)
}

/** A file name for this device made of a remote label. The extension survives every cut. */
internal fun cloudLocalName(label: String): String {
    val shown = cloudDisplayName(label).dropLastWhile(Char::isHighSurrogate)
    // The display name is cut at its end, where the extension of a long label was.
    val extension = cloudNameExtension(label)
    val whole = if (shown.endsWith(extension)) shown else shown + extension
    val clean = whole.map { if (it in "\"*:<>?\\|" || it == '\u007f') '_' else it }.joinToString("")
    val end = cloudNameExtension(clean)
    return clean.removeSuffix(end).utf8Prefix(MaxLocalNameBytes - end.length) + end
}

/** `report (2).pdf` */
internal fun cloudNumberedName(name: String, number: Int): String {
    val extension = cloudNameExtension(name)
    val end = " ($number)$extension"
    return name.removeSuffix(extension).utf8Prefix(MaxLocalNameBytes - end.length) + end
}

/** Names for all entries of one download below [tree]. Two entries never get the same place. */
internal class CloudTreePlaces(private val tree: String) {
    private val taken = mutableMapOf<List<String>, MutableSet<String>>()

    /** The path of a folder. As a place it is `CloudPlace.InTree(tree, path).encode()`. */
    fun folder(parent: List<String>, label: String): List<String> = parent + unique(parent, label)

    fun file(parent: List<String>, label: String): String =
        CloudPlace.InTree(tree, parent + unique(parent, label)).encode()

    // Most Android storage does not tell upper and lower case apart.
    private fun unique(parent: List<String>, label: String): String {
        val names = taken.getOrPut(parent.map { it.lowercase(Locale.ROOT) }) { mutableSetOf() }
        val name = cloudLocalName(label)
        var candidate = name
        var number = 2
        while (!names.add(candidate.lowercase(Locale.ROOT))) candidate = cloudNumberedName(name, number++)
        return candidate
    }
}

/**
 * Places below [tree] for the files of one job, by their paths on the host and without the folder
 * that all of them share. A file whose path is not known gets none. The same list always leads to
 * the same places, so files that move one after another do not collide.
 */
internal fun cloudFolderPlaces(tree: String, paths: List<String?>): List<String?> {
    val split = paths.map { path -> path?.split('/')?.filter { it.isNotEmpty() }?.takeIf { it.isNotEmpty() } }
    val shared = split.filterNotNull().map { it.dropLast(1) }.reduceOrNull { all, next ->
        all.zip(next).takeWhile { (a, b) -> a == b }.map { it.first }
    }.orEmpty().size
    val places = CloudTreePlaces(tree)
    val folders = mutableMapOf<List<String>, List<String>>(emptyList<String>() to emptyList())
    return split.map { path ->
        if (path == null) return@map null
        val parents = path.subList(shared, path.size - 1)
        for (depth in 1..parents.size) {
            val folder = parents.subList(0, depth)
            if (folder !in folders) {
                folders[folder] = places.folder(folders.getValue(folder.dropLast(1)), folder.last())
            }
        }
        places.file(folders.getValue(parents), path.last())
    }
}

// ---- the person's files ----

internal data class CloudDocument(
    val uri: String, val name: String?, val directory: Boolean, val size: Long?, val canRename: Boolean,
)

/** [size] is exact, or null if the provider does not know it. */
internal class CloudInput(val stream: InputStream, val size: Long?) : Closeable {
    override fun close() = stream.close()
}

internal interface CloudOutput : Closeable {
    fun write(bytes: ByteArray)

    /** Syncs, checks the length where that is possible, and closes. */
    fun finish()
}

/** Blocking access to document providers. Every failure is a [TransferFileException]. */
internal interface CloudDocuments {
    fun root(tree: String): CloudDocument

    /** Null: it does not exist. */
    fun find(uri: String): CloudDocument?
    fun children(folder: CloudDocument): List<CloudDocument>

    /** The provider may choose another name. */
    fun create(folder: CloudDocument, mime: String, name: String): CloudDocument
    fun rename(document: CloudDocument, name: String): CloudDocument
    fun delete(document: CloudDocument)
    fun input(uri: String): CloudInput

    /** Empties the document. */
    fun output(uri: String): CloudOutput
}

internal inline fun <T> cloudFileCall(work: () -> T): T = try {
    work()
} catch (error: Exception) {
    throw cloudFileFailure(error)
}

/** Nothing of the original error is passed on: it can contain names and URIs. */
internal fun cloudFileFailure(error: Exception): TransferFileException = when {
    error is TransferFileException -> error
    generateSequence<Throwable>(error) { it.cause }.take(8).any {
        it is ErrnoException && (it.errno == OsConstants.ENOSPC || it.errno == OsConstants.EDQUOT)
    } -> TransferFileException.NoSpace()
    error is SecurityException || error is FileNotFoundException || error is IllegalArgumentException ->
        TransferFileException.Gone()
    else -> TransferFileException.Failed()
}

private inline fun quietly(work: () -> Unit): Boolean = try {
    work()
    true
} catch (_: Exception) {
    false
}

internal class AndroidCloudDocuments(context: Context) : CloudDocuments {
    private val resolver = context.applicationContext.contentResolver

    override fun root(tree: String): CloudDocument {
        val uri = cloudFileCall {
            Uri.parse(tree).let { DocumentsContract.buildDocumentUriUsingTree(it, DocumentsContract.getTreeDocumentId(it)) }
        }
        return find(uri.toString())?.takeIf { it.directory } ?: throw TransferFileException.Gone()
    }

    override fun find(uri: String): CloudDocument? = cloudFileCall {
        val document = Uri.parse(uri)
        query(document) { document }?.firstOrNull()
    }

    override fun children(folder: CloudDocument): List<CloudDocument> = cloudFileCall {
        val parent = Uri.parse(folder.uri)
        val list = DocumentsContract.buildChildDocumentsUriUsingTree(parent, DocumentsContract.getDocumentId(parent))
        query(list) { DocumentsContract.buildDocumentUriUsingTree(parent, it) } ?: throw TransferFileException.Gone()
    }

    override fun create(folder: CloudDocument, mime: String, name: String): CloudDocument = cloudFileCall {
        val created = DocumentsContract.createDocument(resolver, Uri.parse(folder.uri), mime, name)
            ?: throw TransferFileException.Failed()
        val document = try {
            find(created.toString())
        } catch (_: TransferFileException) {
            null
        }
        if (document == null) {
            quietly { DocumentsContract.deleteDocument(resolver, created) }
            throw TransferFileException.Failed()
        }
        document
    }

    override fun rename(document: CloudDocument, name: String): CloudDocument = cloudFileCall {
        val renamed = DocumentsContract.renameDocument(resolver, Uri.parse(document.uri), name)
            ?: throw TransferFileException.Failed()
        find(renamed.toString()) ?: throw TransferFileException.Failed()
    }

    override fun delete(document: CloudDocument) = cloudFileCall {
        if (!DocumentsContract.deleteDocument(resolver, Uri.parse(document.uri))) throw TransferFileException.Failed()
    }

    override fun input(uri: String): CloudInput = cloudFileCall {
        val file = resolver.openFileDescriptor(Uri.parse(uri), "r") ?: throw TransferFileException.Gone()
        CloudInput(ParcelFileDescriptor.AutoCloseInputStream(file), file.statSize.takeIf { it >= 0 })
    }

    override fun output(uri: String): CloudOutput = cloudFileCall {
        AndroidCloudOutput(resolver.openFileDescriptor(Uri.parse(uri), "wt") ?: throw TransferFileException.Gone())
    }

    private fun query(uri: Uri, document: (String) -> Uri): List<CloudDocument>? {
        val cursor = resolver.query(uri, Projection, null, null, null) ?: return null
        return cursor.use { rows ->
            val found = mutableListOf<CloudDocument>()
            while (rows.moveToNext()) {
                val id = rows.getString(0) ?: continue
                found += CloudDocument(
                    uri = document(id).toString(),
                    name = rows.getString(1),
                    directory = rows.getString(2) == DocumentsContract.Document.MIME_TYPE_DIR,
                    size = if (rows.isNull(3)) null else rows.getLong(3).takeIf { it >= 0 },
                    canRename = !rows.isNull(4) &&
                        rows.getInt(4) and DocumentsContract.Document.FLAG_SUPPORTS_RENAME != 0,
                )
            }
            found
        }
    }

    private companion object {
        val Projection = arrayOf(
            DocumentsContract.Document.COLUMN_DOCUMENT_ID,
            DocumentsContract.Document.COLUMN_DISPLAY_NAME,
            DocumentsContract.Document.COLUMN_MIME_TYPE,
            DocumentsContract.Document.COLUMN_SIZE,
            DocumentsContract.Document.COLUMN_FLAGS,
        )
    }
}

private class AndroidCloudOutput(private val file: ParcelFileDescriptor) : CloudOutput {
    private val stream = FileOutputStream(file.fileDescriptor)
    private var written = 0L

    override fun write(bytes: ByteArray) = cloudFileCall {
        stream.write(bytes)
        written += bytes.size
    }

    override fun finish() = cloudFileCall {
        file.use { open ->
            try {
                open.fileDescriptor.sync()
            } catch (_: SyncFailedException) {
                // A pipe to the provider cannot be synced.
            }
            val size = open.statSize
            if (size >= 0 && size != written) throw TransferFileException.Failed()
        }
    }

    override fun close() = cloudFileCall { file.close() }
}

/**
 * The files of the transfers. Nothing appears under its final name before it is complete, as far
 * as the provider allows that, and no file is overwritten unless the rule says so. [removing] is
 * true while a transfer is being deleted: only then may a single chosen document disappear.
 */
internal class CloudTransferFiles(
    private val documents: CloudDocuments,
    private val now: () -> Long = { System.nanoTime() / 1_000_000 },
    private val removing: () -> Boolean,
) : TransferFiles {
    private class Listing(val at: Long, val names: MutableMap<String, CloudDocument>)

    // Guards everything below and each change of names, so that two files never publish at once.
    private val lock = Any()
    private val listings = mutableMapOf<String, Listing>()
    /** Temporary names of the sinks that are alive. */
    private val claims = mutableSetOf<String>()

    private inline fun <T> locked(work: () -> T): T = synchronized(lock) {
        try {
            cloudFileCall(work)
        } catch (error: TransferFileException) {
            // An outdated listing may be the reason.
            if (error !is TransferFileException.Exists) listings.clear()
            throw error
        }
    }

    override fun check(place: String, rule: MobileLocalRule, size: ULong?) {
        when (val at = CloudPlace.parse(place)) {
            is CloudPlace.Document -> cloudFileCall { documents.find(at.uri) } ?: throw TransferFileException.Gone()
            is CloudPlace.View -> CloudFileHandoff.sealedPart(at.id) ?: throw TransferFileException.Gone()
            is CloudPlace.InTree -> locked {
                val folder = findFolder(at.tree, at.path.dropLast(1))
                val found = folder?.let { names(it, fresh = rule == MobileLocalRule.REPLACE)[at.path.last()] }
                if (found != null) refuseTaken(found, rule)
            }
        }
    }

    override fun createFolder(place: String) {
        val at = CloudPlace.parse(place) as? CloudPlace.InTree ?: throw TransferFileException.Failed()
        locked { openFolder(at.tree, at.path) }
    }

    override fun openSource(place: String): TransferSource {
        val at = CloudPlace.parse(place) as? CloudPlace.Document ?: throw TransferFileException.Failed()
        return DocumentSource(at.uri)
    }

    override fun openSink(place: String, rule: MobileLocalRule): TransferSink = when (val at = CloudPlace.parse(place)) {
        is CloudPlace.Document -> DocumentSink(at)
        is CloudPlace.InTree -> TreeSink(place, at, rule)
        is CloudPlace.View -> ViewSink(at.id)
    }

    private fun refuseTaken(found: CloudDocument, rule: MobileLocalRule) {
        when (rule) {
            MobileLocalRule.NEW_ONLY, MobileLocalRule.SKIP -> throw TransferFileException.Exists()
            MobileLocalRule.REPLACE -> if (found.directory) throw TransferFileException.Exists()
            MobileLocalRule.KEEP_BOTH -> Unit
        }
    }

    // The functions down to `remove` need [lock].

    /** Reading a large folder again for each of its files would take quadratic time. */
    private fun names(folder: CloudDocument, fresh: Boolean = false): MutableMap<String, CloudDocument> {
        val time = now()
        listings.values.removeIf { time - it.at !in 0 until ListingMillis }
        if (!fresh) listings[folder.uri]?.let { return it.names }
        val names = LinkedHashMap<String, CloudDocument>()
        for (child in documents.children(folder)) child.name?.let { names.putIfAbsent(it, child) }
        listings[folder.uri] = Listing(time, names)
        return names
    }

    private fun child(folder: CloudDocument, name: String): CloudDocument? {
        val names = names(folder)
        val found = names[name]
            ?: names.entries.firstOrNull { it.value.directory && it.key.equals(name, ignoreCase = true) }?.value
        if (found != null && !found.directory) throw TransferFileException.Exists()
        return found
    }

    private fun findFolder(tree: String, path: List<String>): CloudDocument? {
        var folder = documents.root(tree)
        for (name in path) folder = child(folder, name) ?: return null
        return folder
    }

    private fun openFolder(tree: String, path: List<String>): CloudDocument {
        var folder = documents.root(tree)
        for (name in path) folder = child(folder, name) ?: createFolder(folder, name)
        return folder
    }

    private fun createFolder(parent: CloudDocument, name: String): CloudDocument {
        val made = create(parent, DocumentsContract.Document.MIME_TYPE_DIR, name)
        if (made.name != name) {
            quietly { remove(parent, made) }
            throw TransferFileException.Failed()
        }
        return made
    }

    private fun create(folder: CloudDocument, mime: String, name: String): CloudDocument =
        documents.create(folder, mime, name).also { made ->
            made.name?.let { listings[folder.uri]?.names?.put(it, made) }
        }

    private fun move(folder: CloudDocument, document: CloudDocument, name: String): CloudDocument {
        val moved = documents.rename(document, name)
        val names = listings[folder.uri]?.names
        document.name?.let { names?.remove(it) }
        moved.name?.let { names?.put(it, moved) }
        return moved
    }

    private fun remove(folder: CloudDocument, document: CloudDocument) {
        documents.delete(document)
        document.name?.let { listings[folder.uri]?.names?.remove(it) }
    }

    /** Whether the document has exactly this content. Unreadable counts as different. */
    private fun matches(document: CloudDocument, size: ULong, digest: ByteArray): Boolean {
        val wanted = size.toLong()
        if (document.directory || (document.size != null && document.size != wanted)) return false
        return try {
            cloudFileCall {
                documents.input(document.uri).use { input ->
                    if (document.size == null && input.size != wanted) return false
                    val hash = CloudBlake3()
                    val buffer = ByteArray(FileBufferBytes)
                    var total = 0L
                    while (true) {
                        val count = input.stream.read(buffer)
                        if (count < 0) break
                        total += count
                        if (total > wanted) return false
                        hash.update(buffer, 0, count)
                    }
                    total == wanted && MessageDigest.isEqual(hash.digest(), digest)
                }
            }
        } catch (_: TransferFileException) {
            false
        }
    }

    private inner class DocumentSource(private val uri: String) : TransferSource {
        private var input: CloudInput? = null
        private var ended = false
        private var failed = false

        override fun size(): ULong? = cloudFileCall { documents.input(uri).use { it.size?.toULong() } }

        @Synchronized
        override fun read(max: UInt): ByteArray {
            // Opening it again would silently start at the beginning.
            if (failed) throw TransferFileException.Failed()
            if (ended || max == 0u) return ByteArray(0)
            try {
                val open = input ?: documents.input(uri).also { input = it }
                val buffer = ByteArray(max.coerceAtMost(MaxReadBytes.toUInt()).toInt())
                var count = 0
                while (count == 0) count = open.stream.read(buffer)
                if (count > 0) return if (count == buffer.size) buffer else buffer.copyOf(count)
                ended = true
                open.close()
                input = null
                return ByteArray(0)
            } catch (error: Exception) {
                failed = true
                quietly { input?.close() }
                input = null
                throw cloudFileFailure(error)
            }
        }
    }

    /** One chosen document is written in place, because its folder is not accessible. */
    private inner class DocumentSink(private val at: CloudPlace.Document) : TransferSink {
        private var output: CloudOutput? = null
        private var started = false
        private var finished = false

        override fun holds(size: ULong, digest: ByteArray): Boolean {
            val document = cloudFileCall { documents.find(at.uri) } ?: throw TransferFileException.Gone()
            return matches(document, size, digest)
        }

        override fun restart() {
            close()
            started = true
            output = cloudFileCall { documents.output(at.uri) }
        }

        override fun write(bytes: ByteArray) = cloudFileCall {
            (output ?: throw TransferFileException.Failed()).write(bytes)
        }

        override fun finish() {
            cloudFileCall { (output ?: throw TransferFileException.Failed()).finish() }
            output = null
            finished = true
        }

        override fun discard() {
            if (finished) return
            close()
            cloudFileCall {
                val document = documents.find(at.uri) ?: return
                // An unknown size does not count as empty.
                if (!started && !at.fresh && document.size != 0L) return
                // A paused or stopped transfer ends here as well and still needs its place. Whoever wrote
                // only empties it, because [removing] can mean another transfer: a cancel opens a new sink.
                if (removing() && !started) documents.delete(document) else documents.output(at.uri).finish()
            }
        }

        private fun close() {
            quietly { output?.close() }
            output = null
        }
    }

    private inner class ViewSink(private val id: String) : TransferSink {
        private var output: FileOutputStream? = null
        private var finished = false

        private fun reservation() = CloudFileHandoff.sealedPart(id) ?: throw TransferFileException.Gone()

        override fun holds(size: ULong, digest: ByteArray): Boolean = false

        override fun restart() {
            close()
            output = cloudFileCall { FileOutputStream(reservation().part) }
        }

        override fun write(bytes: ByteArray) = cloudFileCall {
            (output ?: throw TransferFileException.Failed()).write(bytes)
        }

        override fun finish() {
            cloudFileCall {
                val stream = output ?: throw TransferFileException.Failed()
                stream.fd.sync()
                stream.close()
                output = null
                val reservation = reservation()
                if (reservation.part.length() != reservation.size) throw TransferFileException.Failed()
            }
            finished = true
        }

        override fun discard() {
            if (finished) return
            close()
            val part = CloudFileHandoff.sealedPart(id)?.part ?: return
            cloudFileCall { FileOutputStream(part).close() }
        }

        private fun close() {
            quietly { output?.close() }
            output = null
        }
    }

    /** Writes `harw-….part` next to the destination and renames it when it is complete. */
    private inner class TreeSink(
        place: String, private val at: CloudPlace.InTree, private val rule: MobileLocalRule,
    ) : TransferSink {
        private val key = "harw-" + sha256Hex(place.encodeToByteArray()).take(16)
        /** The replaced file, until the new one has its name. */
        private val kept = "$key.old"
        private val name = at.path.last()
        private var folder: CloudDocument? = null
        private var claim: String? = null
        /** What this sink created and did not publish yet. */
        private var document: CloudDocument? = null
        /** The provider cannot rename, so [document] has its final name already. */
        private var direct = false
        private var output: CloudOutput? = null

        override fun holds(size: ULong, digest: ByteArray): Boolean {
            val candidates = locked {
                val parent = findFolder(at.tree, at.path.dropLast(1)) ?: return false
                val names = repaired(parent)
                val copies = if (rule == MobileLocalRule.KEEP_BOTH) (1..99).map { cloudNumberedName(name, it) } else emptyList()
                (listOf(name) + copies).mapNotNull { names[it] }
            }
            // Outside the lock: reading a large file takes a while.
            return candidates.any { matches(it, size, digest) }
        }

        override fun restart() {
            abandon()
            val target = locked {
                val parent = openFolder(at.tree, at.path.dropLast(1))
                folder = parent
                repaired(parent)[name]?.let { refuseTaken(it, rule) }
                removeLeftovers(parent)
                val part = create(parent, PlainMime, claimName())
                document = part
                if (!part.canRename) {
                    remove(parent, part)
                    document = null
                    document = createDirectly(parent)
                    direct = true
                }
                checkNotNull(document)
            }
            output = cloudFileCall { documents.output(target.uri) }
        }

        override fun write(bytes: ByteArray) = cloudFileCall {
            (output ?: throw TransferFileException.Failed()).write(bytes)
        }

        override fun finish() {
            cloudFileCall { (output ?: throw TransferFileException.Failed()).finish() }
            output = null
            locked {
                val parent = folder ?: throw TransferFileException.Failed()
                val own = document ?: throw TransferFileException.Failed()
                if (direct) {
                    // The listing still has the size from before the content.
                    listings.remove(parent.uri)
                } else {
                    publish(parent, own)
                }
                document = null
                releaseClaim()
            }
        }

        override fun discard() {
            abandon()
            locked {
                val parent = folder ?: findFolder(at.tree, at.path.dropLast(1)) ?: return
                repaired(parent)
                removeLeftovers(parent)
            }
        }

        private fun abandon() {
            quietly { output?.close() }
            output = null
            locked {
                val parent = folder
                val own = document
                if (parent != null && own != null) quietly { remove(parent, own) }
                document = null
                direct = false
                releaseClaim()
            }
        }

        private fun claimName(): String {
            var number = 1
            while (true) {
                val candidate = if (number == 1) "$key.part" else "$key-$number.part"
                if (claims.add(candidate)) return candidate.also { claim = it }
                number++
            }
        }

        private fun releaseClaim() {
            claim?.let { claims.remove(it) }
            claim = null
        }

        /** Parts of an earlier process. Those of a living sink are claimed. */
        private fun removeLeftovers(parent: CloudDocument) {
            names(parent).filterKeys { it.startsWith(key) && it.endsWith(".part") && it !in claims }
                .values.toList().forEach { part -> quietly { remove(parent, part) } }
        }

        /** Ends a replacement that was interrupted between its steps. */
        private fun repaired(parent: CloudDocument): Map<String, CloudDocument> {
            val known = names(parent, fresh = rule == MobileLocalRule.REPLACE)
            val old = known[kept] ?: return known
            if (name in known) remove(parent, old) else move(parent, old, name)
            return names(parent)
        }

        private fun createDirectly(parent: CloudDocument): CloudDocument {
            val names = names(parent, fresh = true)
            val target = if (rule == MobileLocalRule.KEEP_BOTH) freeName(names) else name
            if (target in names) throw TransferFileException.Exists()
            val made = create(parent, PlainMime, target)
            if (made.name != target && rule != MobileLocalRule.KEEP_BOTH) {
                quietly { remove(parent, made) }
                throw TransferFileException.Exists()
            }
            return made
        }

        private fun freeName(names: Map<String, CloudDocument>): String {
            var candidate = name
            var number = 2
            while (candidate in names) candidate = cloudNumberedName(name, number++)
            return candidate
        }

        private fun publish(parent: CloudDocument, own: CloudDocument) {
            val names = names(parent, fresh = rule == MobileLocalRule.REPLACE)
            if (rule == MobileLocalRule.KEEP_BOTH) {
                move(parent, own, freeName(names))
                return
            }
            val existing = names[name]
            if (existing == null) {
                settle(parent, own)
                return
            }
            refuseTaken(existing, rule)
            val old = move(parent, existing, kept)
            try {
                settle(parent, own)
            } catch (error: Exception) {
                quietly { move(parent, old, name) }
                throw error
            }
            // If this fails, the next sink for this place does it.
            quietly { remove(parent, old) }
        }

        /** A rename never overwrites: a provider chooses another name if this one was taken meanwhile. */
        private fun settle(parent: CloudDocument, own: CloudDocument) {
            val placed = move(parent, own, name)
            if (placed.name == name) return
            document = placed
            if (quietly { remove(parent, placed) }) document = null
            throw TransferFileException.Exists()
        }
    }
}

/** Plain BLAKE3 without a key. It only recognises a file that an earlier run already published. */
internal class CloudBlake3 {
    private val block = ByteArray(BlockBytes)
    private var blockLength = 0
    /** Finished blocks of the present chunk. */
    private var blocks = 0
    private var chunk = 0L
    private var chain = Start.copyOf()
    /** Roots of finished subtrees, the largest first. */
    private val stack = ArrayDeque<IntArray>()
    private val state = IntArray(16)
    private val words = IntArray(16)

    fun update(bytes: ByteArray, offset: Int = 0, length: Int = bytes.size) {
        var at = offset
        val end = offset + length
        while (at < end) {
            // The last block waits, because only the end of the input tells its flags.
            if (blockLength == BlockBytes) finishBlock()
            val count = minOf(BlockBytes - blockLength, end - at)
            bytes.copyInto(block, blockLength, at, at + count)
            blockLength += count
            at += count
        }
    }

    fun digest(): ByteArray {
        readBlock()
        var node = chain
        var counter = chunk
        var length = blockLength
        var flags = startFlag() or ChunkEnd
        for (left in stack.asReversed()) {
            val right = compress(node, counter, length, flags)
            left.copyInto(words, 0)
            right.copyInto(words, 8)
            node = Start
            counter = 0L
            length = BlockBytes
            flags = Parent
        }
        val root = compress(node, 0L, length, flags or Root)
        return ByteArray(32) { (root[it / 4] ushr (8 * (it % 4))).toByte() }
    }

    private fun startFlag() = if (blocks == 0) ChunkStart else 0

    private fun finishBlock() {
        readBlock()
        if (blocks < ChunkBlocks - 1) {
            chain = compress(chain, chunk, BlockBytes, startFlag())
            blocks++
        } else {
            push(compress(chain, chunk, BlockBytes, ChunkEnd))
            chain = Start
            blocks = 0
        }
        blockLength = 0
    }

    /** Joins as many subtrees as the number of chunks has zero bits at its end. */
    private fun push(finished: IntArray) {
        chunk++
        var right = finished
        var total = chunk
        while (total and 1L == 0L) {
            stack.removeLast().copyInto(words, 0)
            right.copyInto(words, 8)
            right = compress(Start, 0L, BlockBytes, Parent)
            total = total shr 1
        }
        stack.addLast(right)
    }

    /** Little endian; what the block does not fill counts as zero. */
    private fun readBlock() {
        block.fill(0, blockLength, BlockBytes)
        for (word in 0 until 16) {
            val at = word * 4
            words[word] = (block[at].toInt() and 0xff) or ((block[at + 1].toInt() and 0xff) shl 8) or
                ((block[at + 2].toInt() and 0xff) shl 16) or (block[at + 3].toInt() shl 24)
        }
    }

    /** One node over [words]. */
    private fun compress(node: IntArray, counter: Long, length: Int, flags: Int): IntArray {
        node.copyInto(state, 0)
        Start.copyInto(state, 8, 0, 4)
        state[12] = counter.toInt()
        state[13] = (counter ushr 32).toInt()
        state[14] = length
        state[15] = flags
        for (order in Schedule) {
            mix(0, 4, 8, 12, words[order[0]], words[order[1]])
            mix(1, 5, 9, 13, words[order[2]], words[order[3]])
            mix(2, 6, 10, 14, words[order[4]], words[order[5]])
            mix(3, 7, 11, 15, words[order[6]], words[order[7]])
            mix(0, 5, 10, 15, words[order[8]], words[order[9]])
            mix(1, 6, 11, 12, words[order[10]], words[order[11]])
            mix(2, 7, 8, 13, words[order[12]], words[order[13]])
            mix(3, 4, 9, 14, words[order[14]], words[order[15]])
        }
        return IntArray(8) { state[it] xor state[it + 8] }
    }

    private fun mix(a: Int, b: Int, c: Int, d: Int, first: Int, second: Int) {
        state[a] += state[b] + first
        state[d] = (state[d] xor state[a]).rotateRight(16)
        state[c] += state[d]
        state[b] = (state[b] xor state[c]).rotateRight(12)
        state[a] += state[b] + second
        state[d] = (state[d] xor state[a]).rotateRight(8)
        state[c] += state[d]
        state[b] = (state[b] xor state[c]).rotateRight(7)
    }

    private companion object {
        const val BlockBytes = 64
        const val ChunkBlocks = 16
        const val ChunkStart = 1
        const val ChunkEnd = 2
        const val Parent = 4
        const val Root = 8

        val Start = intArrayOf(
            0x6A09E667, 0xBB67AE85.toInt(), 0x3C6EF372, 0xA54FF53A.toInt(),
            0x510E527F, 0x9B05688C.toInt(), 0x1F83D9AB, 0x5BE0CD19,
        )
        private val Order = intArrayOf(2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8)
        /** The order of the message words in each of the seven rounds. */
        val Schedule: List<IntArray> = generateSequence(IntArray(16) { it }) { last ->
            IntArray(16) { last[Order[it]] }
        }.take(7).toList()
    }
}
