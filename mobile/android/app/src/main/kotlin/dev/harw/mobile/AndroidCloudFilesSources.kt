package dev.harw.mobile

import com.google.gson.JsonObject
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject
import uniffi.harw_mobile_ffi.CloudBrowseException
import uniffi.harw_mobile_ffi.MobileCore
import uniffi.harw_mobile_ffi.MobileFileChange
import uniffi.harw_mobile_ffi.MobileFileDownload
import uniffi.harw_mobile_ffi.MobileFilePath
import uniffi.harw_mobile_ffi.MobileFileSource
import uniffi.harw_mobile_ffi.MobilePathEntry
import uniffi.harw_mobile_ffi.MobileTransferException
import uniffi.harw_mobile_ffi.MobileTrashEntry
import uniffi.harw_mobile_ffi.ServerProfile
import uniffi.harw_mobile_ffi.parseServerProfile

private fun fileFailure(issue: CloudFileIssue): Nothing = throw CloudFileException(issue)

internal fun checkFilePin(candidate: ServerProfile, existing: Collection<ServerProfile>) {
    if (candidate.onion == null) fileFailure(CloudFileIssue.OnionRequired)
    for (pin in existing) {
        if (pin.serverNodeId == candidate.serverNodeId || pin.onion == candidate.onion ||
            pin.serverPublicKeyHex == candidate.serverPublicKeyHex) {
            if (pin.onion != candidate.onion || pin.serverNodeId != candidate.serverNodeId ||
                pin.serverPublicKeyHex != candidate.serverPublicKeyHex) fileFailure(CloudFileIssue.IdentityChanged)
        }
    }
}

// Files consumes a public server pin. Parse the entire input before discarding
// enrollment and status-only fields, then verify the exact bytes to be stored.
internal fun publicFilePin(document: String, parse: (String) -> ServerProfile): Pair<ServerProfile, String> {
    if (document.length > 128 * 1024) fileFailure(CloudFileIssue.InvalidProfile)
    fun checked(text: String): ServerProfile = try {
        parse(text)
    } catch (cancelled: CancellationException) {
        throw cancelled
    } catch (_: Exception) {
        fileFailure(CloudFileIssue.InvalidProfile)
    }

    val expected = checked(document).copy(adminUrl = null, ownerStatusHub = null)
    val onion = expected.onion ?: fileFailure(CloudFileIssue.OnionRequired)
    val projected = JsonObject().apply {
        addProperty("version", expected.version.toLong())
        addProperty("label", expected.label)
        if (expected.endpoint.isNotEmpty()) addProperty("endpoint", expected.endpoint)
        addProperty("server_node_id", expected.serverNodeId)
        addProperty("server_public_key_hex", expected.serverPublicKeyHex)
        addProperty("onion", onion)
    }.toString()
    val verified = checked(projected)
    if (verified != expected) fileFailure(CloudFileIssue.IdentityChanged)
    return verified to projected
}

/** Only owner-selected public profile documents are durable. Cached entries retain object
 * identity so forgetting and re-adding the same pin invalidates earlier transfers. */
internal class CloudFilePins(private val store: DeviceStore) {
    private val cache = mutableMapOf<String, Map<String, ServerProfile>>()
    private val revision = MutableStateFlow(0L)
    private val pinLeases = mutableMapOf<Pair<String, String>, MutableSet<() -> Unit>>()
    val changes = revision.asStateFlow()

    private fun read() = store.readFilePins()?.let(::JSONObject) ?: JSONObject()
    private fun documents(db: JSONObject, owner: String): List<String> {
        val array = db.optJSONArray(owner) ?: return emptyList()
        if (array.length() > 8) fileFailure(CloudFileIssue.Storage)
        return (0 until array.length()).map(array::getString)
    }

    @Synchronized fun all(owner: String): Map<String, ServerProfile> = cache.getOrPut(owner) {
        documents(read(), owner).map(::parseServerProfile).associateBy { it.serverNodeId }
    }

    @Synchronized fun hasCurrentPin(owner: String, pin: ServerProfile): Boolean =
        cache[owner]?.get(pin.serverNodeId) === pin

    /** Retire an exact consumer before a forgotten pin can be selected again. */
    @Synchronized fun leasePin(owner: String, pin: ServerProfile, retire: () -> Unit): AutoCloseable? {
        if (!hasCurrentPin(owner, pin)) return null
        val key = owner to pin.serverNodeId
        pinLeases.getOrPut(key) { mutableSetOf() }.add(retire)
        return AutoCloseable {
            synchronized(this) {
                pinLeases[key]?.let { leases ->
                    leases.remove(retire)
                    if (leases.isEmpty()) pinLeases.remove(key)
                }
            }
        }
    }

    @Synchronized fun add(owner: String, anchor: ServerProfile, document: String, requireVisit: () -> Unit) {
        val (candidate, projected) = publicFilePin(document, ::parseServerProfile)
        val pins = all(owner)
        checkFilePin(candidate, pins.values + anchor)
        if (candidate.serverNodeId == anchor.serverNodeId || candidate.serverNodeId in pins) return
        if (pins.size >= 8) fileFailure(CloudFileIssue.TooLarge)
        val db = read()
        val updated = db.put(owner, JSONArray(documents(db, owner) + projected)).toString()
        requireVisit()
        store.writeFilePins(updated)
        cache[owner] = pins + (candidate.serverNodeId to candidate)
        revision.value += 1
    }

    @Synchronized fun remove(owner: String, id: String) {
        val pins = all(owner)
        if (id !in pins) return
        val db = read()
        val kept = documents(db, owner).filter { parseServerProfile(it).serverNodeId != id }
        if (kept.isEmpty()) db.remove(owner) else db.put(owner, JSONArray(kept))
        store.writeFilePins(db.toString())
        cache[owner] = pins - id
        pinLeases.remove(owner to id)?.forEach { it() }
        revision.value += 1
    }

    @Synchronized fun clearCache() {
        cache.clear()
        val leases = pinLeases.values.flatten()
        pinLeases.clear()
        leases.forEach { it() }
        revision.value += 1
    }
}

/** Without an else, so that a new refusal cannot stay without its own meaning. */
internal fun cloudRefusal(error: CloudBrowseException): CloudFileException = when (error) {
    is CloudBrowseException.OnionRequired -> CloudFileException(CloudFileIssue.OnionRequired)
    is CloudBrowseException.InvalidProfile -> CloudFileException(CloudFileIssue.InvalidProfile)
    is CloudBrowseException.IdentityChanged -> CloudFileException(CloudFileIssue.IdentityChanged)
    is CloudBrowseException.Offline -> CloudFileException(CloudFileIssue.Offline)
    is CloudBrowseException.Unsupported -> CloudFileException(CloudFileIssue.Unsupported)
    is CloudBrowseException.NotShared -> CloudFileException(CloudFileIssue.NotShared)
    is CloudBrowseException.Revoked -> CloudFileException(CloudFileIssue.Revoked)
    is CloudBrowseException.Changed -> CloudFileException(CloudFileIssue.Changed)
    is CloudBrowseException.TooLarge -> CloudFileException(CloudFileIssue.TooLarge)
    is CloudBrowseException.Busy -> CloudFileException(CloudFileIssue.Busy)
    is CloudBrowseException.Transfer -> CloudFileException(CloudFileIssue.TransferFailed)
    is CloudBrowseException.Cancelled -> CloudFileException(CloudFileIssue.Cancelled)
    is CloudBrowseException.NotWritable -> CloudFileException(CloudFileIssue.NotWritable)
    is CloudBrowseException.Exists -> CloudFileException(CloudFileIssue.Exists)
    is CloudBrowseException.NotEmpty -> CloudFileException(CloudFileIssue.NotEmpty)
    is CloudBrowseException.Reload -> CloudFileException(CloudFileIssue.Reload)
    is CloudBrowseException.NoSpace -> CloudFileException(CloudFileIssue.NoSpace)
    is CloudBrowseException.PatchMismatch -> CloudFileException(CloudFileIssue.PatchMismatch, error.line.toLong())
    is CloudBrowseException.CannotKeepAttributes -> CloudFileException(CloudFileIssue.CannotKeepAttributes)
    is CloudBrowseException.HoldsPrivatePath -> CloudFileException(CloudFileIssue.HoldsPrivatePath)
    is CloudBrowseException.HiddenContent -> CloudFileException(CloudFileIssue.HiddenContent, error.count.toLong())
    is CloudBrowseException.NoTrash -> CloudFileException(CloudFileIssue.NoTrash)
    is CloudBrowseException.OutcomeUnknown -> CloudFileException(CloudFileIssue.OutcomeUnknown)
    is CloudBrowseException.Conflict -> CloudFileException(CloudFileIssue.Conflict)
    is CloudBrowseException.Unavailable -> CloudFileException(CloudFileIssue.Unavailable)
    is CloudBrowseException.Unanswered -> CloudFileException(CloudFileIssue.Unanswered)
    is CloudBrowseException.Locked -> CloudFileException(CloudFileIssue.Locked)
    is CloudBrowseException.VisitRefused -> CloudFileException(CloudFileIssue.VisitRefused)
    is CloudBrowseException.Invalid -> CloudFileException(CloudFileIssue.Invalid)
}

private suspend fun <T> fileCall(block: suspend () -> T): T = try {
    withContext(Dispatchers.IO) { block() }
} catch (e: CancellationException) {
    throw e
} catch (e: CloudFileException) {
    throw e
} catch (e: CloudBrowseException) {
    throw cloudRefusal(e)
} catch (_: java.io.IOException) {
    fileFailure(CloudFileIssue.Storage)
} catch (_: org.json.JSONException) {
    fileFailure(CloudFileIssue.Storage)
}

/** Starts a reference that is no path. No valid path can hold a line break. */
private const val NoPath = "\n"

/** [directory] is the path of the folder in its export, or null for the export itself. */
internal fun cloudSealedEntry(directory: String?, row: MobilePathEntry): CloudFileEntry = CloudFileEntry(
    reference = if (row.addressable) cloudPath(directory, row.name) else NoPath + row.revision + NoPath + row.label,
    label = if (row.addressable) row.name else row.label,
    isDirectory = row.directory, size = row.size?.toLong(), revision = row.revision, addressable = row.addressable,
)

internal fun cloudPath(directory: String?, name: String): String = if (directory == null) name else "$directory/$name"

internal class AndroidCloudFilesSources(
    private val anchor: ServerProfile, private val device: String, private val pins: CloudFilePins,
    private val core: suspend (ServerProfile) -> MobileCore, override val transfers: CloudTransfers,
    private val current: () -> Boolean,
) : CloudFilesSources {
    override val owner = device + "/" + anchor.chatgptGatewayScope()
    /** [limited]: made without the keys, so it can only read and tells nothing about its host. */
    private class Link(val pin: ServerProfile, val source: MobileFileSource, val limited: Boolean) {
        fun end() {
            source.invalidate()
            source.close()
        }
    }
    private val links = mutableMapOf<String, Link>()
    @Volatile private var closed = false

    private fun requireVisit() {
        if (closed || !current()) fileFailure(CloudFileIssue.Revoked)
    }
    private fun pin(id: String): ServerProfile {
        requireVisit()
        return if (id == anchor.serverNodeId) anchor else pins.all(owner)[id] ?: fileFailure(CloudFileIssue.Revoked)
    }
    private fun checkLink(link: Link) {
        if (pin(link.pin.serverNodeId) !== link.pin) fileFailure(CloudFileIssue.Revoked)
    }
    private suspend fun link(id: String): Link {
        val selected = pin(id)
        // Also mounts the route, so it comes before every use of a source.
        val native = core(selected)
        synchronized(links) { links[id]?.takeIf { it.pin === selected } }?.let { return it }
        val made = open(native, selected)
        var stored = false
        try {
            currentCoroutineContext().ensureActive()
            return synchronized(links) {
                requireVisit()
                if (pin(id) !== selected) fileFailure(CloudFileIssue.Revoked)
                links[id]?.takeIf { it.pin === selected } ?: made.also {
                    dropLink(id)
                    links[id] = it
                    stored = true
                }
            }
        } finally {
            if (!stored) made.end()
        }
    }
    private suspend fun open(native: MobileCore, selected: ServerProfile): Link {
        try {
            return Link(selected, transfers.source(anchor, selected), limited = false)
        } catch (_: MobileTransferException) {
            // Reading needs neither the keys nor the stored transfers.
        } catch (error: IllegalStateException) {
            if (error is CancellationException) throw error
        }
        return Link(selected, native.cloudFileSource(anchor, selected), limited = true)
    }
    private fun dropLink(id: String, expected: Link? = null) = synchronized(links) {
        if (expected == null || links[id] === expected) links.remove(id)?.end()
        Unit
    }

    /** What the end of the core or source looks like. The person did not cancel anything. */
    private fun ended(id: String, link: Link, error: CloudBrowseException): Exception {
        if (error is CloudBrowseException.Offline || error is CloudBrowseException.Revoked ||
            error is CloudBrowseException.Cancelled) dropLink(id, link)
        return if (error is CloudBrowseException.Cancelled && !closed) CloudFileException(CloudFileIssue.Offline) else error
    }
    private fun closedUnder(id: String, link: Link, error: IllegalStateException): Nothing {
        if (error is CancellationException) throw error
        dropLink(id, link)
        fileFailure(if (closed) CloudFileIssue.Cancelled else CloudFileIssue.Offline)
    }
    private suspend fun <T> useSource(id: String, sealed: Boolean = false, op: suspend (Link) -> T): T = fileCall {
        val active = if (sealed) sealedLink(id) else link(id)
        try {
            op(active).also { checkLink(active) }
        } catch (e: CloudBrowseException) {
            throw ended(id, active, e)
        } catch (e: IllegalStateException) {
            closedUnder(id, active, e)
        }
    }

    /** A link with the keys. Without them nothing reaches the host, so nothing may look like its answer. */
    private suspend fun sealedLink(id: String): Link {
        val first = link(id)
        if (!first.limited) return first
        // The keys may be open again.
        dropLink(id, first)
        return link(id).also { if (it.limited) fileFailure(CloudFileIssue.Locked) }
    }

    /**
     * Runs [op] only if the host offers it, and otherwise nothing is sent. [refused] is what
     * "unsupported" means as the answer of a host that does offer it.
     */
    private suspend fun <T> onHost(link: Link, refused: CloudFileIssue, op: suspend (Link) -> T): T {
        if (!link.source.supportsChanges()) fileFailure(CloudFileIssue.Unsupported)
        checkLink(link)
        return try {
            op(link)
        } catch (_: CloudBrowseException.Unsupported) {
            // The host can have come back with another version meanwhile.
            fileFailure(if (link.source.supportsChanges()) refused else CloudFileIssue.Unsupported)
        }
    }
    private suspend fun <T> useSealed(
        id: String, refused: CloudFileIssue = CloudFileIssue.Unsupported, op: suspend (Link) -> T,
    ): T = useSource(id, sealed = true) { onHost(it, refused, op) }

    /**
     * For what changes something. An answer is passed on even if the visit ended meanwhile, and
     * whatever leaves the outcome open is [CloudFileIssue.Unanswered]. [refused] is as in [onHost].
     */
    private suspend fun <T> send(id: String, refused: CloudFileIssue, op: suspend (Link) -> T): T = fileCall {
        val active = sealedLink(id)
        // Nothing is sent for a pin that was forgotten while the link was made.
        checkLink(active)
        try {
            onHost(active, refused, op)
        } catch (e: CloudBrowseException) {
            throw ended(id, active, e)
        } catch (e: IllegalStateException) {
            closedUnder(id, active, e)
        } catch (e: CloudFileException) {
            throw e
        } catch (_: Exception) {
            fileFailure(CloudFileIssue.Unanswered)
        }
    }

    override suspend fun device() = fileCall {
        requireVisit()
        val own = core(anchor).enrollment()
        val key = own.publicKeyHex
        if (key.length % 2 != 0 || key.any { Character.digit(it, 16) < 0 }) fileFailure(CloudFileIssue.Invalid)
        val hash = CloudBlake3()
        hash.update(ByteArray(key.length / 2) { key.substring(it * 2, it * 2 + 2).toInt(16).toByte() })
        CloudFileDevice(own.nodeId, hash.digest().joinToString("") { "%02x".format(it.toInt() and 0xff) })
    }
    override suspend fun sources() = fileCall {
        requireVisit()
        (listOf(anchor) + pins.all(owner).values.filter { it.serverNodeId != anchor.serverNodeId })
            .map { CloudFileSource(it.serverNodeId, serverProfileLabel(it.label), it !== anchor) }
    }
    override suspend fun addProfile(document: String) = fileCall {
        requireVisit()
        pins.add(owner, anchor, document, ::requireVisit)
    }
    override suspend fun forget(sourceId: String) = fileCall {
        requireVisit()
        if (sourceId == anchor.serverNodeId) fileFailure(CloudFileIssue.InvalidProfile)
        pins.remove(owner, sourceId)
        dropLink(sourceId)
    }
    override suspend fun exports(sourceId: String): List<CloudFileExport> {
        // The keys may be open again.
        synchronized(links) { links[sourceId]?.takeIf { it.limited } }?.let { dropLink(sourceId, it) }
        return useSource(sourceId) { link ->
            if (link.limited) return@useSource readable(link, CloudFileAccess.Limited)
            if (!link.source.supportsChanges()) return@useSource readable(link, CloudFileAccess.OldHost)
            val exports = try {
                link.source.exportsV2()
            } catch (_: CloudBrowseException.Locked) {
                return@useSource readable(link, CloudFileAccess.Limited)
            }
            exports.map {
                CloudFileExport(
                    it.id, it.label, it.absolutePath,
                    when {
                        it.writable -> CloudFileAccess.Writable
                        it.mayAllowWriting -> CloudFileAccess.MayAllow
                        else -> CloudFileAccess.ReadOnly
                    },
                )
            }
        }
    }
    private suspend fun readable(link: Link, access: CloudFileAccess) =
        link.source.listExports().map { CloudFileExport(it.id, it.label, it.absolutePath, access) }

    override suspend fun directory(
        sourceId: String, export: CloudFileExport, directory: String?, hidden: Boolean, cursor: String?,
    ): CloudFilePage = if (export.sealed) useSealed(sourceId) { link ->
        // The host always lists the hidden names that this device may see.
        val page = link.source.listPath(export.id, directory, cursor)
        val entries = page.entries.map { cloudSealedEntry(directory, it) }
        val shown = if (hidden) entries else entries.filterNot { it.label.startsWith(".") }
        CloudFilePage(shown, page.nextCursor, page.leftOut, concealed = shown.size < entries.size)
    } else useSource(sourceId) { link ->
        val page = link.source.listDirectory(export.id, directory, hidden, cursor)
        CloudFilePage(page.entries.map { CloudFileEntry(it.reference, it.label, it.directory, it.size?.toLong(), it.revision) }, page.nextCursor)
    }
    override suspend fun open(sourceId: String, exportId: String, entry: String, revision: String): CloudFileStream =
        useSource(sourceId) { link ->
            val download = link.source.openFile(exportId, entry, revision)
            try {
                checkLink(link)
                FileStream(download) { checkLink(link) }
            } catch (error: Exception) {
                download.cancelTransfer()
                download.close()
                throw error
            }
        }

    override suspend fun text(sourceId: String, path: MobileFilePath) =
        useSealed(sourceId, CloudFileIssue.NotText) { it.source.readText(path) }
    override suspend fun stat(sourceId: String, path: MobileFilePath) = useSealed(sourceId) { it.source.stat(path) }
    override suspend fun search(
        sourceId: String, export: CloudFileExport, path: String?, name: String?, text: String?,
    ) = useSealed(sourceId) { it.source.search(export.id, path, name, text) }
    override suspend fun trash(sourceId: String, export: CloudFileExport, after: String?) =
        useSealed(sourceId) { it.source.trash(export.id, after) }
    override suspend fun tree(sourceId: String, path: MobileFilePath) = useSealed(sourceId) { it.source.folderFiles(path) }

    override suspend fun change(sourceId: String, change: MobileFileChange) =
        send(sourceId, CloudFileIssue.NotAllowedHere) { it.source.change(change) }
    override suspend fun restore(sourceId: String, changeId: String, entry: MobileTrashEntry, to: String?) =
        send(sourceId, CloudFileIssue.NotAllowedHere) { it.source.restore(changeId, entry, to) }
    override suspend fun purge(sourceId: String, changeId: String, entry: MobileTrashEntry) =
        send(sourceId, CloudFileIssue.NotAllowedHere) { it.source.purge(changeId, entry) }
    // An older host does not know this operation.
    override suspend fun emptyTrash(sourceId: String, changeId: String, newest: MobileTrashEntry, count: Int) =
        send(sourceId, CloudFileIssue.Unsupported) { it.source.emptyTrash(changeId, newest, count.toULong()) }
    override suspend fun allowWriting(sourceId: String, export: CloudFileExport) =
        send(sourceId, CloudFileIssue.Unsupported) { it.source.allowWriting(export.id) }
    override suspend fun newChangeId(sourceId: String) = useSource(sourceId) { it.source.newChangeId() }

    override suspend fun preview(sourceId: String, old: String, new: String) =
        useSource(sourceId) { it.source.previewChange(old, new) }
    override suspend fun smallest(sourceId: String, old: String, new: String) =
        useSource(sourceId) { it.source.smallestChange(old, new) }
    override suspend fun rebase(sourceId: String, base: String, mine: String, theirs: String) =
        useSource(sourceId) { it.source.rebaseChange(base, mine, theirs) }

    override fun close() = synchronized(links) {
        closed = true
        links.keys.toList().forEach { dropLink(it) }
    }
}

private class FileStream(private val download: MobileFileDownload, private val check: () -> Unit) : CloudFileStream {
    override val length = download.sizeBytes().toLong()
    private var end: ByteArray? = null
    override suspend fun next(): CloudFileBlock = fileCall {
        check()
        end?.let { return@fileCall CloudFileBlock.End(it) }
        val block = download.nextBlock()
        check()
        end = block.finalSha256
        if (block.bytes.isEmpty()) CloudFileBlock.End(end ?: fileFailure(CloudFileIssue.TransferFailed))
        else CloudFileBlock.Data(block.bytes)
    }
    override fun cancel() = download.cancelTransfer()
    override fun close() { download.cancelTransfer(); download.close() }
}
