package dev.harw.mobile

import android.content.Context
import android.net.Uri
import android.provider.DocumentsContract
import java.util.UUID
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Semaphore
import kotlinx.coroutines.sync.withPermit
import kotlinx.coroutines.withContext

internal fun Exception.cloudIssue(): CloudFileIssue = when (this) {
    is CancellationException -> throw this
    is CloudFileException -> issue
    is java.io.IOException -> CloudFileIssue.Storage
    else -> CloudFileIssue.TransferFailed
}

internal class CloudFileBrowser(
    private val app: Context, private val port: CloudFilesSources, private val scope: CoroutineScope,
    val ownerCurrent: () -> Boolean,
) {
    val pickerKey = "cloud-files-save-" + UUID.randomUUID()
    var awaitingProfile by mutableStateOf(false)
    var profileDocument by mutableStateOf<Uri?>(null)
        private set

    fun receiveProfile(uri: Uri?) {
        if (awaitingProfile) profileDocument = uri?.takeIf { ownerCurrent() && it.scheme == "content" }
        awaitingProfile = false
    }

    fun takeProfile(uri: Uri): Boolean {
        if (uri != profileDocument) return false
        profileDocument = null
        return ownerCurrent()
    }

    var saveRequest by mutableStateOf<CloudFileSave<Uri>?>(null)
        private set
    data class TreeRequest(val folder: CloudFolder, val entries: List<CloudFileEntry>, val target: Uri? = null)
    var treeRequest by mutableStateOf<TreeRequest?>(null)
        private set

    fun beginDownload(): Boolean {
        val location = folder ?: return false
        val entries = selectedEntries
        if (!ownerCurrent() || busy || entries.isEmpty() || treeRequest != null) return false
        treeRequest = TreeRequest(location, entries)
        return true
    }

    fun receiveTree(uri: Uri?) {
        val request = treeRequest ?: return
        if (request.target != null) return
        treeRequest = if (uri?.scheme == "content" && DocumentsContract.isTreeUri(uri) && validDownload(request)) {
            request.copy(target = uri)
        } else null
    }

    private fun validDownload(request: TreeRequest): Boolean =
        ownerCurrent() && folder == request.folder && page?.entries?.containsAll(request.entries) == true

    fun beginSave(entry: CloudFileEntry): Boolean {
        val selected = folder ?: return false
        if (saveRequest != null || entry.isDirectory || !ownerCurrent() || page?.entries?.contains(entry) != true) return false
        saveRequest = CloudFileSave(selected, entry)
        return true
    }

    fun receiveDestination(uri: Uri?) {
        saveRequest = saveRequest?.receive(uri, ownerCurrent(), folder, page)
    }

    fun takeSave(request: CloudFileSave<Uri>): Boolean {
        if (saveRequest !== request || request.destination == null) return false
        saveRequest = null
        return request.valid(ownerCurrent(), folder, page)
    }

    fun close() {
        cancel()
        saveRequest = null
        treeRequest = null
        profileDocument = null
        awaitingProfile = false
        folder = null
        device = null
        page = null
        prefetchedHome = null
        catalog = emptyList()
        visitedCursors = emptySet()
        clearSelection()
        knownShared = emptySet()
        port.close()
    }

    var tab by mutableStateOf(CloudFilesTab.Devices)
    var device by mutableStateOf<CloudFileSource?>(null)
    var folder by mutableStateOf<CloudFolder?>(null)
        private set
    var catalog by mutableStateOf(emptyList<CloudCatalogRow>())
        private set
    private var knownShared = emptySet<String>()
    val devices get() = visibleCloudSources(catalog, knownShared)
    var page by mutableStateOf<CloudFilePage?>(null)
        private set
    private var visitedCursors = emptySet<String>()
    var selection by mutableStateOf(emptySet<String>())
        private set
    val selectedEntries get() = page?.entries.orEmpty().filter { it.reference in selection }
    val hasParent: Boolean get() = parentFolder() != null
    var issue by mutableStateOf<CloudFileIssue?>(null)
    var busy by mutableStateOf(false)
        private set
    var progress by mutableStateOf<Pair<Long, Long>?>(null)
        private set
    private var job: Job? = null
    @Volatile private var ticket: Any? = null
    private var stream: CloudFileStream? = null
    private val prefs = app.getSharedPreferences(UI_PREFS, Context.MODE_PRIVATE)
    var hidden by mutableStateOf(prefs.getBoolean("cloud_files_show_hidden", false))
        private set

    private fun perform(block: suspend (Any) -> Unit) {
        cancel()
        val token = Any()
        ticket = token
        issue = null
        busy = true
        job = scope.launch {
            try {
                checkCurrent(token)
                block(token)
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (failure: Exception) {
                if (ticket === token) record(failure.cloudIssue())
            } finally {
                if (ticket === token) {
                    busy = false
                    progress = null
                    stream = null
                    ticket = null
                }
            }
        }
    }

    fun cancel() {
        ticket = null
        job?.cancel()
        stream?.cancel()
        stream = null
        progress = null
        busy = false
    }

    private suspend fun checkCurrent(token: Any) {
        currentCoroutineContext().ensureActive()
        if (ticket !== token || !ownerCurrent()) throw CloudFileException(CloudFileIssue.Revoked)
    }

    private fun record(error: CloudFileIssue) {
        issue = error
        val selection = folder ?: return
        if (error == CloudFileIssue.Revoked || error == CloudFileIssue.NotShared ||
            error == CloudFileIssue.IdentityChanged || error == CloudFileIssue.OnionRequired ||
            error == CloudFileIssue.Offline || error == CloudFileIssue.Unsupported
        ) {
            CloudFileHandoff.withdraw(app, selection.source.id)
            saveRequest = null
            treeRequest = null
            catalog = catalog.filterNot { it.source.id == selection.source.id }
            folder = null
            page = null
            visitedCursors = emptySet()
            clearSelection()
            device = null
            if (error != CloudFileIssue.Offline) knownShared -= selection.source.id
        } else if (error == CloudFileIssue.Changed) {
            folder = CloudFolder(selection.source, selection.export)
            saveRequest = null
            treeRequest = null
            page = null
            visitedCursors = emptySet()
            clearSelection()
        }
    }

    private suspend fun loadCatalog(token: Any, warmHome: Boolean = false) {
        catalogLoaded = false
        prefetchedHome = null
        catalog = emptyList()
        val sources = port.sources()
        checkCurrent(token)
        val limiter = Semaphore(3)
        val rows = mutableMapOf<String, CloudCatalogRow>()
        knownShared = knownShared.intersect(sources.map { it.id }.toSet())
        coroutineScope {
            for (source in sources) launch {
                val row = limiter.withPermit {
                    try {
                        CloudCatalogRow(source, port.exports(source.id))
                    } catch (e: Exception) {
                        CloudCatalogRow(source, emptyList(), e.cloudIssue())
                    }
                }
                checkCurrent(token)
                if (row.issue == null || row.issue in setOf(CloudFileIssue.Revoked, CloudFileIssue.NotShared,
                        CloudFileIssue.IdentityChanged, CloudFileIssue.OnionRequired, CloudFileIssue.Unsupported)) {
                    CloudFileHandoff.retain(app, source.id, row.exports.map { it.id }.toSet())
                }
                if (row.exports.isNotEmpty()) knownShared += source.id
                else if (row.issue != CloudFileIssue.Offline) knownShared -= source.id
                rows[source.id] = row
                // A slow Onion source does not hold up access to another device's completed catalog.
                catalog = sources.mapNotNull { rows[it.id] }
                if (warmHome && !source.removable) {
                    homeExport(row)?.let { export ->
                        val showHidden = hidden
                        val result = try {
                            port.directory(source.id, export.id, null, showHidden, null)
                        } catch (error: Exception) {
                            error.cloudIssue()
                            null
                        }
                        checkCurrent(token)
                        if (result != null) prefetchedHome = HomeListing(CloudFolder(source, export), showHidden, result)
                    }
                }
            }
        }
        catalogLoaded = true
        if (device != null && devices.none { it.source.id == device?.id }) device = null
    }

    private data class HomeListing(val folder: CloudFolder, val hidden: Boolean, val page: CloudFilePage)
    private var prefetchedHome: HomeListing? = null
    private var catalogLoaded = false

    fun prepare() {
        if (!catalogLoaded && !busy) {
            if (folder == null) perform { loadCatalog(it, warmHome = true) } else refresh()
        }
    }

    fun refresh() {
        val location = folder
        if (location == null) perform { loadCatalog(it) }
        else list(location)
    }

    private fun list(location: CloudFolder) {
        folder = location
        page = null
        visitedCursors = emptySet()
        clearSelection()
        treeRequest = null
        val ready = prefetchedHome?.takeIf { it.folder == location && it.hidden == hidden && ownerCurrent() }
        prefetchedHome = null
        if (ready != null) {
            cancel()
            issue = null
            page = ready.page
            return
        }
        perform { token ->
            val result = port.directory(location.source.id, location.export.id, location.crumbs.last().id, hidden, null)
            checkCurrent(token)
            page = result
        }
    }

    fun enter(source: CloudFileSource, export: CloudFileExport) = list(CloudFolder(source, export))
    private fun homeExport(row: CloudCatalogRow) = row.exports.firstOrNull { it.absolutePath == "/root" }
        ?: row.exports.firstOrNull { it.label == "Home" }

    fun openSource(row: CloudCatalogRow) {
        device = row.source
        homeExport(row)?.let { enter(row.source, it) }
    }
    fun descend(entry: CloudFileEntry) {
        val location = folder ?: return
        if (page?.entries?.contains(entry) == true) location.child(entry)?.let { list(it) }
    }
    fun loadNextPage() {
        if (busy || issue != null) return
        val location = folder ?: return
        val listing = page ?: return
        val next = listing.nextCursor ?: return
        perform { token ->
            val result = port.directory(location.source.id, location.export.id, location.crumbs.last().id, hidden, next)
            checkCurrent(token)
            val requested = visitedCursors + next
            page = listing.append(result, requested)
            visitedCursors = requested
        }
    }

    fun toggleSelection(entry: CloudFileEntry) {
        if (!ownerCurrent() || page?.entries?.contains(entry) != true) return
        selection = if (entry.reference in selection) selection - entry.reference else selection + entry.reference
    }

    fun clearSelection() {
        selection = emptySet()
    }

    fun up() { parentFolder()?.let { list(it) } }

    private fun parentFolder(): CloudFolder? {
        val location = folder ?: return null
        val exports = catalog.firstOrNull { it.source.id == location.source.id }?.exports.orEmpty()
        return location.parent(exports)
    }
    fun toggleHidden(value: Boolean) {
        hidden = value
        prefs.edit().putBoolean("cloud_files_show_hidden", value).apply()
        folder?.let { list(it) }
    }
    fun back(exit: () -> Unit) {
        if (selection.isNotEmpty()) {
            clearSelection()
            return
        }
        cancel()
        val location = folder
        when {
            location != null && hasParent -> up()
            location != null -> { folder = null; page = null; treeRequest = null; refresh() }
            device != null -> { device = null; refresh() }
            tab == CloudFilesTab.Profiles -> { tab = CloudFilesTab.Devices; refresh() }
            else -> exit()
        }
    }

    fun add(readDocument: suspend () -> String) = perform { token ->
        val document = readDocument()
        checkCurrent(token)
        port.addProfile(document)
        loadCatalog(token)
    }

    fun forget(source: CloudFileSource) = perform { token ->
        port.forget(source.id)
        CloudFileHandoff.withdraw(app, source.id)
        knownShared -= source.id
        loadCatalog(token)
    }

    fun copyText(entry: CloudFileEntry, copy: (String) -> Unit) {
        if (!entry.canCopyText()) return
        transfer(entry) { local ->
            val text = withContext(Dispatchers.IO) { readCloudClipboardText(local.ready) }
            if (!ownerCurrent() || !CloudFileHandoff.current(local)) throw CloudFileException(CloudFileIssue.Revoked)
            copy(text)
        }
    }

    fun download(request: TreeRequest, complete: () -> Unit) {
        if (treeRequest !== request || request.target == null) return
        treeRequest = null
        if (!validDownload(request)) return
        val includeHidden = hidden
        perform { token ->
            val target = CloudFileTreeTarget(app, request.target, ownerCurrent)
            for (entry in request.entries) downloadEntry(request.folder, entry, target, target.root, includeHidden, token)
            checkCurrent(token)
            clearSelection()
            complete()
        }
    }

    private suspend fun downloadEntry(
        location: CloudFolder, entry: CloudFileEntry, target: CloudFileTreeTarget, parent: Uri,
        includeHidden: Boolean, token: Any, depth: Int = 0,
    ) {
        checkCurrent(token)
        if (depth > 64) throw CloudFileException(CloudFileIssue.Changed)
        val name = cloudDisplayName(entry.label)
        if (!entry.isDirectory) {
            verifiedDownload(location, entry, token) { local -> target.save(parent, name, local) }
            return
        }
        val folder = target.directory(parent, name)
        val seen = mutableSetOf<String>()
        val entries = mutableSetOf<String>()
        var cursor: String? = null
        do {
            val batch = port.directory(location.source.id, location.export.id, entry.reference, includeHidden, cursor)
            checkCurrent(token)
            for (child in batch.entries) {
                if (!entries.add(child.reference)) throw CloudFileException(CloudFileIssue.Changed)
                if (entries.size > MaxCloudDirectoryEntries) throw CloudFileException(CloudFileIssue.TooLarge)
                downloadEntry(location, child, target, folder, includeHidden, token, depth + 1)
            }
            cursor = batch.nextCursor
            if (cursor != null && !seen.add(cursor)) throw CloudFileException(CloudFileIssue.Changed)
        } while (cursor != null)
    }

    fun transfer(
        entry: CloudFileEntry, onFailure: suspend () -> Unit = {}, handoff: suspend (CloudFileHandoff.Reservation) -> Unit,
    ) {
        val location = folder ?: return
        if (entry.isDirectory || page?.entries?.contains(entry) != true) return
        perform { token ->
            try {
                verifiedDownload(location, entry, token, handoff)
            } catch (error: Exception) {
                onFailure()
                throw error
            }
        }
    }

    private suspend fun verifiedDownload(
        location: CloudFolder, entry: CloudFileEntry, token: Any,
        handoff: suspend (CloudFileHandoff.Reservation) -> Unit,
    ) {
        var opened: CloudFileStream? = null
        var complete = false
        var reservation: CloudFileHandoff.Reservation? = null
        try {
            val remote = port.open(location.source.id, location.export.id, entry.reference, entry.revision)
            opened = remote
            checkCurrent(token)
            stream = remote
            progress = 0L to remote.length
            withContext(Dispatchers.IO) {
                val draft = CloudFileHandoff.reserve(app, remote.length, location.source.id, location.export.id, remote::cancel)
                reservation = draft
                draft.part.outputStream().use { out ->
                    verifyCloudDownload(remote, entry.size, out, ownerCurrent) { count ->
                        if (ticket === token) progress = count to remote.length
                    }
                }
                currentCoroutineContext().ensureActive()
                CloudFileHandoff.promote(draft)
            }
            checkCurrent(token)
            handoff(requireNotNull(reservation))
            complete = true
        } finally {
            try {
                reservation?.let { CloudFileHandoff.discard(it) }
                if (!complete) opened?.cancel()
            } finally {
                if (ticket === token) stream = null
                opened?.close()
            }
        }
    }
}
