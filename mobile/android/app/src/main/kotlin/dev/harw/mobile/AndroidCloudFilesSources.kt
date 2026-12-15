package dev.harw.mobile

import com.google.gson.JsonObject
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.flow.MutableStateFlow
import kotlinx.coroutines.flow.asStateFlow
import kotlinx.coroutines.withContext
import org.json.JSONArray
import org.json.JSONObject
import uniffi.harw_mobile_ffi.CloudBrowseException
import uniffi.harw_mobile_ffi.MobileCore
import uniffi.harw_mobile_ffi.MobileFileDownload
import uniffi.harw_mobile_ffi.MobileFileSource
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

private suspend fun <T> fileCall(block: suspend () -> T): T = try {
    withContext(Dispatchers.IO) { block() }
} catch (e: CancellationException) {
    throw e
} catch (e: CloudFileException) {
    throw e
} catch (e: CloudBrowseException) {
    fileFailure(when (e) {
        is CloudBrowseException.Offline -> CloudFileIssue.Offline
        is CloudBrowseException.OnionRequired -> CloudFileIssue.OnionRequired
        is CloudBrowseException.InvalidProfile -> CloudFileIssue.InvalidProfile
        is CloudBrowseException.IdentityChanged -> CloudFileIssue.IdentityChanged
        is CloudBrowseException.Unsupported -> CloudFileIssue.Unsupported
        is CloudBrowseException.NotShared -> CloudFileIssue.NotShared
        is CloudBrowseException.Revoked -> CloudFileIssue.Revoked
        is CloudBrowseException.Changed -> CloudFileIssue.Changed
        is CloudBrowseException.TooLarge -> CloudFileIssue.TooLarge
        is CloudBrowseException.Cancelled -> CloudFileIssue.Cancelled
        else -> CloudFileIssue.TransferFailed
    })
} catch (_: java.io.IOException) {
    fileFailure(CloudFileIssue.Storage)
} catch (_: org.json.JSONException) {
    fileFailure(CloudFileIssue.Storage)
}

internal class AndroidCloudFilesSources(
    private val anchor: ServerProfile, device: String, private val pins: CloudFilePins,
    private val core: suspend (ServerProfile) -> MobileCore, private val current: () -> Boolean,
) : CloudFilesSources {
    private val owner = device + "/" + anchor.chatgptGatewayScope()
    private data class Link(val pin: ServerProfile, val source: MobileFileSource)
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
        val native = core(selected)
        return synchronized(links) {
            requireVisit()
            if (pin(id) !== selected) fileFailure(CloudFileIssue.Revoked)
            links[id]?.takeIf { it.pin === selected } ?: run {
                dropLink(id)
                Link(selected, native.cloudFileSource(anchor, selected)).also { links[id] = it }
            }
        }
    }
    private fun dropLink(id: String, expected: Link? = null) = synchronized(links) {
        if (expected == null || links[id] === expected) links.remove(id)?.source?.let { it.invalidate(); it.close() }
        Unit
    }
    private suspend fun <T> useSource(id: String, op: suspend (Link) -> T): T = fileCall {
        val active = link(id)
        try {
            op(active).also { checkLink(active) }
        } catch (e: CloudBrowseException) {
            if (e is CloudBrowseException.Offline || e is CloudBrowseException.Revoked) dropLink(id, active)
            throw e
        }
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
    override suspend fun exports(sourceId: String) = useSource(sourceId) { link ->
        link.source.listExports().map { CloudFileExport(it.id, it.label, it.absolutePath) }
    }
    override suspend fun directory(sourceId: String, exportId: String, directory: String?, hidden: Boolean, cursor: String?) =
        useSource(sourceId) { link ->
            val page = link.source.listDirectory(exportId, directory, hidden, cursor)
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
