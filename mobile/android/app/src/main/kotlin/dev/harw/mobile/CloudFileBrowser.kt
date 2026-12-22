package dev.harw.mobile

import android.content.Context
import android.net.Uri
import android.provider.DocumentsContract
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateOf
import androidx.compose.runtime.setValue
import java.util.UUID
import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.CoroutineScope
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.Job
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.coroutineScope
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.flow.first
import kotlinx.coroutines.launch
import kotlinx.coroutines.sync.Semaphore
import kotlinx.coroutines.sync.withPermit
import kotlinx.coroutines.withContext
import uniffi.harw_mobile_ffi.MobileCancelEnd
import uniffi.harw_mobile_ffi.MobileCopy
import uniffi.harw_mobile_ffi.MobileCopyFile
import uniffi.harw_mobile_ffi.MobileDownload
import uniffi.harw_mobile_ffi.MobileDownloadFile
import uniffi.harw_mobile_ffi.MobileExpectedFile
import uniffi.harw_mobile_ffi.MobileFileChange
import uniffi.harw_mobile_ffi.MobileFileChangeResult
import uniffi.harw_mobile_ffi.MobileFileMatch
import uniffi.harw_mobile_ffi.MobileFileOperation
import uniffi.harw_mobile_ffi.MobileFilePath
import uniffi.harw_mobile_ffi.MobileFileSearch
import uniffi.harw_mobile_ffi.MobileFolderFiles
import uniffi.harw_mobile_ffi.MobileLocalRule
import uniffi.harw_mobile_ffi.MobileTargetRule
import uniffi.harw_mobile_ffi.MobileTransfer
import uniffi.harw_mobile_ffi.MobileTransferException
import uniffi.harw_mobile_ffi.MobileTransferFailure
import uniffi.harw_mobile_ffi.MobileTransferFile
import uniffi.harw_mobile_ffi.MobileTransferKind
import uniffi.harw_mobile_ffi.MobileTransferState
import uniffi.harw_mobile_ffi.MobileTrashEntry
import uniffi.harw_mobile_ffi.MobileUpload
import uniffi.harw_mobile_ffi.MobileUploadFile
import uniffi.harw_mobile_ffi.TransferFileException

internal fun Exception.cloudIssue(): CloudFileIssue = when (this) {
    is CancellationException -> throw this
    is CloudFileException -> issue
    is MobileTransferException -> when (this) {
        is MobileTransferException.Locked -> CloudFileIssue.Locked
        is MobileTransferException.NoSpace, is MobileTransferException.LocalFile -> CloudFileIssue.Storage
        is MobileTransferException.TooMany -> CloudFileIssue.TooMany
        is MobileTransferException.HostUnknown, is MobileTransferException.HostsMissing -> CloudFileIssue.HostsUnknown
        is MobileTransferException.PlaceGone -> CloudFileIssue.PlaceGone
        is MobileTransferException.NotPossible, is MobileTransferException.Unknown -> CloudFileIssue.NotPossible
        is MobileTransferException.Invalid -> CloudFileIssue.Invalid
        is MobileTransferException.KeyLost, is MobileTransferException.InUse, is MobileTransferException.AlreadyRunning,
        is MobileTransferException.Storage, is MobileTransferException.Closed -> CloudFileIssue.TransferStore
    }
    is TransferFileException -> if (this is TransferFileException.Gone) CloudFileIssue.PlaceGone else CloudFileIssue.Storage
    is java.io.IOException -> CloudFileIssue.Storage
    else -> CloudFileIssue.TransferFailed
}

// ---- pure helpers (JVM-testable) ----

internal enum class CloudFileAction { Open, Edit, Rename, Move, Copy, Download, SaveAs, CopyPath, CopyText, Delete }

/** The largest text that a host changes. */
internal const val MaxCloudTextBytes = 8L * 1024 * 1024

internal fun CloudFileEntry.canEdit(): Boolean =
    !isDirectory && addressable && (size == null || size <= MaxCloudTextBytes) &&
        cloudViewerMime(label).let { it == null || it.startsWith("text/") }

/** What can be offered for [entries] together. [otherHosts]: there is another device to copy to. */
internal fun cloudFileActions(
    export: CloudFileExport, entries: List<CloudFileEntry>, otherHosts: Boolean,
): Set<CloudFileAction> {
    val single = entries.singleOrNull()
    if (entries.any { !it.addressable }) return if (single != null) setOf(CloudFileAction.CopyPath) else emptySet()
    if (entries.isEmpty()) return emptySet()
    return buildSet {
        add(CloudFileAction.Download)
        if (single != null) {
            add(CloudFileAction.Open)
            add(CloudFileAction.CopyPath)
            if (!single.isDirectory) add(CloudFileAction.SaveAs)
            if (single.canCopyText()) add(CloudFileAction.CopyText)
        }
        if (export.sealed && otherHosts) add(CloudFileAction.Copy)
        if (export.access != CloudFileAccess.Writable) return@buildSet
        add(CloudFileAction.Move)
        add(CloudFileAction.Delete)
        if (single != null) {
            add(CloudFileAction.Rename)
            if (single.canEdit()) add(CloudFileAction.Edit)
        }
    }
}

/** What follows when a change was refused. */
internal enum class CloudChangeNext { Reload, AskHidden, AskPermanent, AskAgain, LookOnly, RefreshAccess, Stop }

internal fun cloudChangeNext(issue: CloudFileIssue): CloudChangeNext = when (issue) {
    CloudFileIssue.Changed, CloudFileIssue.Reload -> CloudChangeNext.Reload
    CloudFileIssue.HiddenContent -> CloudChangeNext.AskHidden
    CloudFileIssue.NoTrash -> CloudChangeNext.AskPermanent
    CloudFileIssue.Unanswered -> CloudChangeNext.AskAgain
    CloudFileIssue.OutcomeUnknown, CloudFileIssue.Conflict -> CloudChangeNext.LookOnly
    CloudFileIssue.NotWritable -> CloudChangeNext.RefreshAccess
    else -> CloudChangeNext.Stop
}

/**
 * Whether [issue] is a final answer to a change that is asked about again. Everything else says
 * nothing about the first request: rights and load are checked before the host looks it up.
 */
internal fun cloudAnswersRepeat(issue: CloudFileIssue): Boolean = when (issue) {
    CloudFileIssue.Changed, CloudFileIssue.Exists, CloudFileIssue.NotEmpty, CloudFileIssue.TooLarge, CloudFileIssue.NoSpace,
    CloudFileIssue.PatchMismatch, CloudFileIssue.CannotKeepAttributes, CloudFileIssue.HoldsPrivatePath,
    CloudFileIssue.HiddenContent, CloudFileIssue.NoTrash, CloudFileIssue.OutcomeUnknown, CloudFileIssue.Conflict,
    CloudFileIssue.NotAllowedHere -> true
    else -> false
}

/** Whether writing there means that programs and start files can be placed. An unknown path counts. */
internal fun cloudWritingIsStrong(export: CloudFileExport): Boolean {
    if (export.label == "Home" || export.label == "Filesystem") return true
    val path = export.absolutePath?.trimEnd('/') ?: return true
    if (path.isEmpty() || path == "/root" || path == "/home" || path == "/Users") return true
    return path.substringBeforeLast('/').let { it == "/home" || it == "/Users" }
}

/** What the owner enters on the host. The words in capitals are the ones used for sharing. */
internal fun cloudAllowCommand(export: CloudFileExport, device: CloudFileDevice): String =
    "harw-cloud-files allow-write --state-dir STATE_DIR --source SOURCE --export ${export.id} " +
        "--tenant TENANT --recipient ${device.id}=${device.fingerprint} --confirm"

/** [name] if a host accepts it exactly like this, and otherwise null. */
internal fun cloudRemoteName(name: String?): String? {
    if (name.isNullOrEmpty() || name == "." || name == ".." || name.any { it == '/' || it.isISOControl() }) return null
    val bytes = try {
        name.encodeToByteArray(throwOnInvalidSequence = true)
    } catch (_: java.nio.charset.CharacterCodingException) {
        return null
    }
    return name.takeIf { bytes.size <= 255 }
}

private const val MaxRemotePathBytes = 4096

/** The folder [path] of the export of [this], without loading anything. Only for sealed exports. */
internal fun CloudFolder.at(path: String?): CloudFolder {
    val root = CloudFolder(source, export)
    if (path == null) return root
    val parts = path.split('/')
    return root.copy(crumbs = root.crumbs + parts.indices.map {
        CloudCrumb(parts.take(it + 1).joinToString("/"), cloudDisplayName(parts[it]), parts[it])
    })
}

private fun parentPath(path: String): String? = path.substringBeforeLast('/', "").ifEmpty { null }

/** The same folder after the access to its export changed. References of the two versions differ. */
internal fun CloudFolder.on(now: CloudFileExport): CloudFolder = when {
    now.sealed == export.sealed -> copy(export = now)
    !now.sealed -> CloudFolder(source, now)
    crumbs.drop(1).any { cloudRemoteName(it.name) == null } -> CloudFolder(source, now)
    else -> CloudFolder(source, now).at(crumbs.drop(1).joinToString("/") { it.name }.ifEmpty { null })
}

/** Whether all [entries] can go into the folder [to] of the same export. */
internal fun cloudMoveFits(entries: List<CloudFileEntry>, to: String?): Boolean = entries.none { entry ->
    parentPath(entry.reference) == to || to == entry.reference || to?.startsWith(entry.reference + "/") == true
}

/** The name of a transfer in the list. */
internal fun cloudTransferName(folder: CloudFolder, entries: List<CloudFileEntry>): String =
    cloudDisplayName(entries.singleOrNull()?.label ?: folder.crumbs.last().name.takeIf { folder.crumbs.size > 1 } ?: folder.export.label)

/** Matches of the content come first, because they show a line. */
internal fun cloudFound(parts: List<MobileFileSearch>): MobileFileSearch = MobileFileSearch(
    matches = parts.flatMap { it.matches }.distinctBy { it.path },
    complete = parts.all { it.complete }, leftOut = parts.any { it.leftOut },
)

internal fun MobileFileMatch.entry(): CloudFileEntry =
    CloudFileEntry(path, path.substringAfterLast('/'), directory, size?.toLong(), revision)

/** [trees] holds everything below each folder of [entries], by its path. */
internal fun cloudDownloadPlan(
    host: String, export: String, tree: String, name: String, entries: List<CloudFileEntry>,
    trees: Map<String, MobileFolderFiles>,
): MobileDownload {
    val places = CloudTreePlaces(tree)
    val folders = mutableListOf<String>()
    val files = mutableListOf<MobileDownloadFile>()
    fun file(path: String, revision: String, size: ULong?, place: String) {
        files += MobileDownloadFile(MobileFilePath(export, path), revision, size, place, MobileLocalRule.KEEP_BOTH)
    }
    for (entry in entries) {
        if (!entry.isDirectory) {
            file(entry.reference, entry.revision, entry.size?.toULong(), places.file(emptyList(), entry.label))
            continue
        }
        val below = trees.getValue(entry.reference)
        val local = mutableMapOf<String, List<String>>()
        for (path in listOf(entry.reference) + below.folders) {
            val parent = if (path == entry.reference) emptyList() else local.getValue(path.substringBeforeLast('/'))
            val place = places.folder(parent, path.substringAfterLast('/'))
            local[path] = place
            folders += CloudPlace.InTree(tree, place).encode()
        }
        for (found in below.files) {
            val parent = local.getValue(found.path.substringBeforeLast('/'))
            file(found.path, found.revision, found.size, places.file(parent, found.path.substringAfterLast('/')))
        }
    }
    return MobileDownload(host, name, folders, files)
}

/** One file or, without a [place], one folder. [path] holds the names as this phone knows them. */
internal data class CloudUploadItem(val path: List<String?>, val place: String? = null)

/** [upload] is null if nothing is left. [unusable]: entries whose names the host cannot accept. */
internal data class CloudUploadPlan(val upload: MobileUpload?, val unusable: Int)

/** Parents come before their children in [items]. [target] is the folder in the export. */
internal fun cloudUploadPlan(
    host: String, export: String, target: String?, name: String, items: List<CloudUploadItem>,
): CloudUploadPlan {
    val folders = mutableListOf<MobileFilePath>()
    val files = mutableListOf<MobileUploadFile>()
    val taken = mutableSetOf<String>()
    var unusable = 0
    for (item in items) {
        val names = item.path.map(::cloudRemoteName)
        val path = if (names.isEmpty() || null in names) null else cloudPath(target, names.joinToString("/"))
        if (path == null || path.encodeToByteArray().size > MaxRemotePathBytes) {
            unusable++
        } else if (item.place == null) {
            if (taken.add(path)) folders += MobileFilePath(export, path)
        } else {
            // Two providers can hand over the same name. One transfer needs different ones.
            val last = path.substringAfterLast('/')
            val parent = parentPath(path)
            var free = path
            var number = 2
            while (!taken.add(free)) free = cloudPath(parent, cloudNumberedName(last, number++))
            files += MobileUploadFile(item.place, MobileFilePath(export, free), MobileTargetRule.KeepBoth)
        }
    }
    val upload = if (folders.isEmpty() && files.isEmpty()) null else MobileUpload(host, name, folders, files)
    return CloudUploadPlan(upload, unusable)
}

/** Copies [entries] of [from] into the folder [target] of [to]. Both are a host and its export. */
internal fun cloudCopyPlan(
    from: Pair<String, String>, to: Pair<String, String>, target: String?, name: String,
    entries: List<CloudFileEntry>, trees: Map<String, MobileFolderFiles>,
): MobileCopy {
    val folders = mutableListOf<MobileFilePath>()
    val files = mutableListOf<MobileCopyFile>()
    for (entry in entries) {
        val parent = parentPath(entry.reference)
        fun place(path: String) =
            MobileFilePath(to.second, cloudPath(target, if (parent == null) path else path.removePrefix("$parent/")))
        fun file(path: String, revision: String, size: ULong?) {
            files += MobileCopyFile(MobileFilePath(from.second, path), revision, size, place(path), MobileTargetRule.KeepBoth)
        }
        if (!entry.isDirectory) {
            file(entry.reference, entry.revision, entry.size?.toULong())
            continue
        }
        val below = trees.getValue(entry.reference)
        (listOf(entry.reference) + below.folders).mapTo(folders, ::place)
        below.files.forEach { file(it.path, it.revision, it.size) }
    }
    return MobileCopy(from.first, to.first, name, folders, files)
}

/** What a failed transfer means for the file that the person wanted to open. */
private fun MobileTransferFailure.issue(): CloudFileIssue = when (this) {
    MobileTransferFailure.SOURCE_CHANGED, MobileTransferFailure.TARGET_CHANGED -> CloudFileIssue.Changed
    MobileTransferFailure.EXISTS -> CloudFileIssue.Exists
    MobileTransferFailure.NOT_SHARED -> CloudFileIssue.NotShared
    MobileTransferFailure.NOT_WRITABLE -> CloudFileIssue.NotWritable
    MobileTransferFailure.NO_SPACE, MobileTransferFailure.LOCAL_FILE, MobileTransferFailure.PLACE_GONE -> CloudFileIssue.Storage
    MobileTransferFailure.HOST_NO_SPACE -> CloudFileIssue.NoSpace
    MobileTransferFailure.TOO_LARGE -> CloudFileIssue.TooLarge
    MobileTransferFailure.HOST_GONE -> CloudFileIssue.HostsUnknown
    MobileTransferFailure.IDENTITY_CHANGED -> CloudFileIssue.IdentityChanged
    MobileTransferFailure.VISIT_REFUSED -> CloudFileIssue.VisitRefused
    MobileTransferFailure.UNSUPPORTED -> CloudFileIssue.NotAllowedHere
    MobileTransferFailure.CONFLICT -> CloudFileIssue.Conflict
    MobileTransferFailure.OUTCOME_UNKNOWN -> CloudFileIssue.OutcomeUnknown
    MobileTransferFailure.DAMAGED, MobileTransferFailure.NEWER_STORE, MobileTransferFailure.KEY_LOST -> CloudFileIssue.TransferStore
    MobileTransferFailure.INTEGRITY, MobileTransferFailure.HOST_REFUSED, MobileTransferFailure.PROTOCOL -> CloudFileIssue.TransferFailed
}

internal fun MobileTransfer.ended(): Boolean = state == MobileTransferState.Done || state is MobileTransferState.Failed

// ---- state of the screen ----

/** A short sentence. [toTransfers]: it offers the list of transfers. */
internal data class CloudNotice(
    val text: Int, val arguments: List<Any> = emptyList(), val quantity: Int? = null, val toTransfers: Boolean = false,
)

/** What is shown instead of the folder. */
internal sealed interface CloudPane {
    data object Files : CloudPane
    data class Search(
        val folder: CloudFolder, val query: String = "", val names: Boolean = true, val contents: Boolean = false,
        /** Null: not searched yet. */
        val found: MobileFileSearch? = null,
    ) : CloudPane {
        val entries: List<CloudFileEntry> get() = found?.matches.orEmpty().map { it.entry() }
    }
    data class Trash(
        val source: CloudFileSource, val export: CloudFileExport,
        /** Null: not loaded yet. */
        val entries: List<MobileTrashEntry>? = null, val next: String? = null,
    ) : CloudPane
    data object Transfers : CloudPane
    /** Chooses the folder for a move in the same export, or for a copy to another device. */
    data class Pick(
        val copy: Boolean, val from: CloudFolder, val entries: List<CloudFileEntry>,
        val folder: CloudFolder? = null, val page: CloudFilePage? = null,
    ) : CloudPane {
        val folders: List<CloudFileEntry> get() = page?.entries.orEmpty().filter { it.isDirectory && it.addressable }
    }
}

/** One change without its ID. */
internal sealed interface CloudAct {
    data class Change(
        val target: MobileFilePath, val expected: MobileExpectedFile, val operation: MobileFileOperation,
    ) : CloudAct
    data class Restore(val entry: MobileTrashEntry, val to: String? = null) : CloudAct
    data class Purge(val entry: MobileTrashEntry) : CloudAct

    val path: String get() = when (this) {
        is Change -> target.path
        is Restore -> entry.origin.path
        is Purge -> entry.origin.path
    }
}

/** What was sent. After no answer exactly this value is sent again and nothing else. */
internal data class CloudSend(val id: String, val act: CloudAct)

/** Changes that are made one after another. [acts] is what is left of [total]. */
internal data class CloudBatch(val source: String, val acts: List<CloudAct>, val total: Int = acts.size) {
    val done: Int get() = total - acts.size
    val name: String get() = cloudDisplayName(acts.first().path.substringAfterLast('/'))

    /** The answer of the person is valid for the first entry only. */
    fun first(change: (MobileFileOperation.Delete) -> MobileFileOperation.Delete): CloudBatch? {
        val act = acts.firstOrNull() as? CloudAct.Change ?: return null
        val delete = act.operation as? MobileFileOperation.Delete ?: return null
        return copy(acts = listOf(act.copy(operation = change(delete))) + acts.drop(1))
    }
}

/** What the person has to decide before a change goes on. It survives a pause of the screen. */
internal sealed interface CloudQuestion {
    data class Hidden(val batch: CloudBatch, val count: Long) : CloudQuestion
    data class Permanent(val batch: CloudBatch) : CloudQuestion
    /** [reason]: why even asking again brought no answer. */
    data class Again(val batch: CloudBatch, val send: CloudSend, val reason: CloudFileIssue) : CloudQuestion
    data class RestoreAs(val batch: CloudBatch, val to: String) : CloudQuestion
}

/** Asks for all exports of a device at once. The answer covers exactly these. */
internal data class CloudWritingQuestion(
    val source: CloudFileSource, val exports: List<CloudFileExport>, val device: CloudFileDevice,
)
internal data class CloudWritingHelp(val export: CloudFileExport, val device: CloudFileDevice)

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
