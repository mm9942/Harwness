package dev.harw.mobile

import android.content.Context
import android.net.Uri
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
        profileDocument = null
        awaitingProfile = false
        folder = null
        device = null
        page = null
        catalog = emptyList()
        previousCursors = emptyList()
        cursor = null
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
    private var previousCursors = emptyList<String?>()
    val hasPrevious get() = previousCursors.isNotEmpty()
    private var cursor: String? = null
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
            catalog = catalog.filterNot { it.source.id == selection.source.id }
            folder = null
            page = null
            previousCursors = emptyList()
            cursor = null
            device = null
            if (error != CloudFileIssue.Offline) knownShared -= selection.source.id
        } else if (error == CloudFileIssue.Changed) {
            folder = CloudFolder(selection.source, selection.export)
            saveRequest = null
            page = null
            cursor = null
            previousCursors = emptyList()
        }
    }

    private suspend fun loadCatalog(token: Any) {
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
            }
        }
        if (device != null && devices.none { it.source.id == device?.id }) device = null
    }

    fun refresh() {
        val location = folder
        if (location == null) perform { loadCatalog(it) }
        else list(location)
    }

    private fun list(location: CloudFolder, at: String? = null, history: List<String?> = emptyList()) {
        folder = location
        page = null
        cursor = at
        previousCursors = history
        perform { token ->
            val result = port.directory(location.source.id, location.export.id, location.crumbs.last().id, hidden, at)
            checkCurrent(token)
            page = result
        }
    }

    fun enter(source: CloudFileSource, export: CloudFileExport) = list(CloudFolder(source, export))
    fun descend(entry: CloudFileEntry) {
        val location = folder ?: return
        if (page?.entries?.contains(entry) == true) location.child(entry)?.let { list(it) }
    }
    fun breadcrumb(index: Int) {
        val location = folder ?: return
        location.ancestor(index)?.let { list(it) }
    }
    fun nextPage() {
        val location = folder ?: return
        val next = page?.nextCursor ?: return
        list(location, next, previousCursors + cursor)
    }
    fun previousPage() {
        val location = folder ?: return
        if (previousCursors.isNotEmpty()) list(location, previousCursors.last(), previousCursors.dropLast(1))
    }
    fun toggleHidden(value: Boolean) {
        hidden = value
        prefs.edit().putBoolean("cloud_files_show_hidden", value).apply()
        folder?.let { list(it) }
    }
    fun back(exit: () -> Unit) {
        cancel()
        val location = folder
        when {
            location != null && location.crumbs.size > 1 -> breadcrumb(location.crumbs.lastIndex - 1)
            location != null -> { folder = null; page = null; refresh() }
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

    fun transfer(
        entry: CloudFileEntry, onFailure: suspend () -> Unit = {}, handoff: suspend (CloudFileHandoff.Reservation) -> Unit,
    ) {
        val location = folder ?: return
        if (entry.isDirectory || page?.entries?.contains(entry) != true) return
        perform { token ->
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
                    try { opened?.close() } finally { if (!complete) onFailure() }
                }
            }
        }
    }
}
