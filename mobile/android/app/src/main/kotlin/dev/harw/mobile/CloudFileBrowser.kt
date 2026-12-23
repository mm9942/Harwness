package dev.harw.mobile

import android.content.Context
import android.net.Uri
import android.provider.DocumentsContract
import androidx.compose.foundation.lazy.LazyListState
import androidx.compose.runtime.getValue
import androidx.compose.runtime.mutableStateListOf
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

internal fun cloudParentPath(path: String): String? = path.substringBeforeLast('/', "").ifEmpty { null }

/** The same folder after the access to its export changed. References of the two versions differ. */
internal fun CloudFolder.on(now: CloudFileExport): CloudFolder = when {
    now.sealed == export.sealed -> copy(export = now)
    !now.sealed -> CloudFolder(source, now)
    crumbs.drop(1).any { cloudRemoteName(it.name) == null } -> CloudFolder(source, now)
    else -> CloudFolder(source, now).at(crumbs.drop(1).joinToString("/") { it.name }.ifEmpty { null })
}

/** Whether all [entries] can go into the folder [to] of the same export. */
internal fun cloudMoveFits(entries: List<CloudFileEntry>, to: String?): Boolean = entries.none { entry ->
    cloudParentPath(entry.reference) == to || to == entry.reference || to?.startsWith(entry.reference + "/") == true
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
            val parent = cloudParentPath(path)
            var free: String = path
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
        val parent = cloudParentPath(entry.reference)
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
    /** Everything from [newest], the first of [count] entries that the person saw, to the oldest. */
    data class EmptyTrash(val newest: MobileTrashEntry, val count: Int) : CloudAct

    val path: String get() = when (this) {
        is Change -> target.path
        is Restore -> entry.origin.path
        is Purge -> entry.origin.path
        is EmptyTrash -> newest.origin.path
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
    /** [count]: all entries that are in the trash. */
    data class EmptyTrash(val export: CloudFileExport, val batch: CloudBatch, val count: Int) : CloudQuestion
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
    /** [uris] is null while the picker is open. With [tree] it is one folder. */
    data class UploadRequest(val folder: CloudFolder, val tree: Boolean, val uris: List<Uri>? = null)
    var uploadRequest by mutableStateOf<UploadRequest?>(null)
        private set
    data class UploadReview(val upload: MobileUpload, val unusable: Int)
    /** Some names cannot be used on the host. Nothing starts before the person knows that. */
    var uploadReview by mutableStateOf<UploadReview?>(null)
        private set
    /** Files at the positions [files] of a transfer need a new place. */
    data class PlaceRequest(
        val id: String, val files: List<Int>, val kind: MobileTransferKind, val name: String, val launched: Boolean = false,
    )
    var placeRequest by mutableStateOf<PlaceRequest?>(null)
        private set

    fun beginDownload(entries: List<CloudFileEntry>): Boolean {
        val location = folder ?: return false
        if (!ownerCurrent() || busy || entries.isEmpty() || treeRequest != null || !entries.all(::known)) return false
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
        ownerCurrent() && folder == request.folder && request.entries.all(::known)

    /** Whether the person can see [entry] now, in the folder or among the results of a search. */
    private fun known(entry: CloudFileEntry): Boolean = page?.entries?.contains(entry) == true ||
        (pane as? CloudPane.Search)?.let { it.folder.source == folder?.source && entry in it.entries } == true

    /** What the request for a destination compares [CloudFileSave.entry] with. */
    private fun visiblePage(): CloudFilePage? =
        (pane as? CloudPane.Search)?.let { CloudFilePage(it.entries, null) } ?: page

    fun beginSave(entry: CloudFileEntry): Boolean {
        val selected = folder ?: return false
        if (busy || saveRequest != null || entry.isDirectory || !ownerCurrent() || !known(entry)) return false
        saveRequest = CloudFileSave(selected, entry)
        return true
    }

    fun receiveDestination(uri: Uri?) {
        saveRequest = saveRequest?.receive(uri, ownerCurrent(), folder, visiblePage())
    }

    fun takeSave(request: CloudFileSave<Uri>): Boolean {
        if (saveRequest !== request || request.destination == null) return false
        saveRequest = null
        return request.valid(ownerCurrent(), folder, visiblePage())
    }

    @Volatile private var closed = false

    /** Nothing is sent afterwards. A text that was not saved is still written to this phone. */
    fun close() {
        editor?.close()
        closed = true
        cancel()
        work?.cancel()
        editor = null
        pane = CloudPane.Files
        question = null
        writingQuestion = null
        writingHelp = null
        saveRequest = null
        treeRequest = null
        uploadRequest = null
        uploadReview = null
        placeRequest = null
        arrival = null
        profileDocument = null
        awaitingProfile = false
        folder = null
        device = null
        page = null
        prefetchedHome = null
        catalog = emptyList()
        drafts = null
        draftsUnread = false
        notices = emptyList()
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
    /** The scroll positions survive the screen, which leaves while the terminal covers it. */
    var folderScroll by mutableStateOf(LazyListState())
        private set
    val catalogScroll = LazyListState()
    val devices get() = visibleCloudSources(catalog, knownShared)
    var page by mutableStateOf<CloudFilePage?>(null)
        private set
    private var visitedCursors = emptySet<String>()
    /** The next page could not be loaded. The entries that are there stay usable. */
    var pageFailed by mutableStateOf(false)
        private set
    /** One change below an open folder loads it again by itself, a second one waits for the person. */
    private var reloaded = false
    var selection by mutableStateOf(emptySet<String>())
        private set
    val selectedEntries get() = page?.entries.orEmpty().filter { it.reference in selection }
    val hasParent: Boolean get() = parentFolder() != null
    var issue by mutableStateOf<CloudFileIssue?>(null)
    var notices by mutableStateOf(emptyList<CloudNotice>())
        private set
    private var browsing by mutableStateOf(false)
    private var working by mutableStateOf(false)
    private var stoppable by mutableStateOf(false)
    val busy: Boolean get() = browsing || working
    /** A change that was sent cannot be called back. */
    val canStop: Boolean get() = browsing || (working && stoppable)
    var progress by mutableStateOf<Pair<Long, Long>?>(null)
        private set
    /** The file that is loaded to be opened. */
    var opening by mutableStateOf<MobileTransfer?>(null)
        private set
    private var job: Job? = null
    /** Changes and the start of transfers. A pause or another folder does not end them. */
    private var work: Job? = null
    @Volatile private var ticket: Any? = null
    private var stream: CloudFileStream? = null
    private val prefs = app.getSharedPreferences(UI_PREFS, Context.MODE_PRIVATE)
    var hidden by mutableStateOf(prefs.getBoolean("cloud_files_show_hidden", false))
        private set

    var pane by mutableStateOf<CloudPane>(CloudPane.Files)
        private set
    var editor by mutableStateOf<CloudFileEditor?>(null)
        private set
    var question by mutableStateOf<CloudQuestion?>(null)
        private set
    var writingQuestion by mutableStateOf<CloudWritingQuestion?>(null)
        private set
    var writingHelp by mutableStateOf<CloudWritingHelp?>(null)
        private set
    private val draftStore = CloudDraftStore(app)
    /** Texts that were not saved yet. Null: not known yet. */
    var drafts by mutableStateOf<List<CloudDraftItem>?>(null)
        private set
    /** The last attempt to find them failed, so there may be some. */
    var draftsUnread by mutableStateOf(false)
        private set

    /** Something waits for the person or for another app, so coming back must not load anything. */
    val waiting: Boolean get() = busy || awaitingProfile || profileDocument != null || saveRequest != null ||
        treeRequest != null || uploadRequest != null || uploadReview != null || placeRequest != null || question != null ||
        writingQuestion != null || writingHelp != null || editor != null || pane != CloudPane.Files

    private fun say(vararg said: CloudNotice) {
        notices = said.toList()
    }

    fun dismissNotices() {
        notices = emptyList()
    }

    /** The screen wrote a file itself. */
    fun fileSaved() = say(CloudNotice(R.string.cloud_files_saved))

    // ---- browsing ----

    /**
     * Reads something. The next read, a pause and [cancel] end it. [keep]: messages stay.
     * [leaves]: a refusal concerns the whole source. [pane]: only the pane is affected.
     */
    private fun perform(
        keep: Boolean = false, leaves: Boolean = true, pane: Boolean = false, block: suspend (Any) -> Unit,
    ) {
        cancel()
        val token = Any()
        ticket = token
        if (!keep) {
            issue = null
            notices = emptyList()
        }
        browsing = true
        job = scope.launch {
            try {
                try {
                    checkCurrent(token)
                    block(token)
                } catch (cancelled: CancellationException) {
                    throw cancelled
                } catch (failure: Exception) {
                    if (ticket !== token) return@launch
                    val reason = failure.cloudIssue()
                    if (pane) issue = reason else recover(token, reason, leaves)
                }
            } finally {
                if (ticket === token) {
                    browsing = false
                    progress = null
                    opening = null
                    stream = null
                    ticket = null
                }
            }
        }
    }

    /** Ends what only reads. Changes, open questions and unsaved texts stay. */
    fun cancel() {
        ticket = null
        job?.cancel()
        stream?.cancel()
        stream = null
        progress = null
        opening = null
        browsing = false
    }

    fun pause() {
        cancel()
        editor?.keep()
    }

    fun stop() {
        if (working && stoppable) work?.cancel()
        cancel()
        issue = CloudFileIssue.Cancelled
    }

    private suspend fun checkCurrent(token: Any) {
        currentCoroutineContext().ensureActive()
        if (ticket !== token || !ownerCurrent()) throw CloudFileException(CloudFileIssue.Revoked)
    }

    private fun endsVisit(error: CloudFileIssue): Boolean =
        error == CloudFileIssue.Revoked || error == CloudFileIssue.NotShared || error == CloudFileIssue.IdentityChanged ||
            error == CloudFileIssue.OnionRequired || error == CloudFileIssue.Unsupported

    private fun changedBelow(error: CloudFileIssue): Boolean =
        error == CloudFileIssue.Changed || error == CloudFileIssue.Reload

    /** Keeps the place wherever that is possible. */
    private suspend fun recover(token: Any, error: CloudFileIssue, leaves: Boolean) {
        issue = error
        val location = folder ?: return
        when {
            endsVisit(error) && leaves -> leave(location.source.id)
            endsVisit(error) || changedBelow(error) -> listAgain(token, location)
            // What was opened before must not outlive a source that cannot be asked.
            error == CloudFileIssue.Offline -> CloudFileHandoff.withdraw(app, location.source.id)
        }
    }

    private fun leave(source: String) {
        CloudFileHandoff.withdraw(app, source)
        saveRequest = null
        treeRequest = null
        uploadRequest = null
        uploadReview = null
        // Whether that change was made is still open, and nobody can be asked any more.
        if (question is CloudQuestion.Again) notices = notices + CloudNotice(R.string.cloud_edit_outcome_unknown)
        question = null
        writingQuestion = null
        writingHelp = null
        if (pane != CloudPane.Transfers) pane = CloudPane.Files
        catalog = catalog.filterNot { it.source.id == source }
        folder = null
        page = null
        visitedCursors = emptySet()
        clearSelection()
        device = null
        knownShared -= source
    }

    /** A folder that is gone leads to the nearest one above it, never out of the export. */
    private suspend fun listAgain(token: Any, start: CloudFolder) {
        var location = start
        while (true) {
            val error = try {
                load(token, location)
                return
            } catch (failure: Exception) {
                failure.cloudIssue()
            }
            if (ticket !== token) return
            val above = location.ancestor(location.crumbs.lastIndex - 1)
            if (changedBelow(error) && above != null) {
                location = above
                continue
            }
            issue = error
            if (endsVisit(error)) leave(location.source.id)
            else if (error == CloudFileIssue.Offline) CloudFileHandoff.withdraw(app, location.source.id)
            return
        }
    }

    private suspend fun load(token: Any, location: CloudFolder) {
        val result = port.directory(location.source.id, location.export, location.crumbs.last().id, hidden, null)
        checkCurrent(token)
        show(location, result)
    }

    private fun show(location: CloudFolder, result: CloudFilePage) {
        if (folder != location) folderScroll = LazyListState()
        folder = location
        page = result
        visitedCursors = emptySet()
        pageFailed = false
        selection = selection.intersect(result.entries.mapTo(HashSet()) { it.reference })
    }

    private suspend fun loadCatalog(token: Any, warmHome: Boolean = false) {
        catalogLoaded = false
        prefetchedHome = null
        catalog = emptyList()
        loadDrafts()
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
                            port.directory(source.id, export, null, showHidden, null)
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
        if (busy) return
        if (!catalogLoaded) {
            if (folder == null) perform { loadCatalog(it, warmHome = true) } else refresh()
        } else if (folder != null && page == null) {
            // A pause can have ended the listing while the screen was covered.
            refresh()
        }
    }

    fun refresh() = reload(keep = false, renew = folder?.export?.access != CloudFileAccess.Writable)

    /** [renew]: what this phone may do there can have changed, so it is asked first. */
    private fun reload(keep: Boolean, renew: Boolean) {
        val location = folder
        reloaded = false
        if (location == null) {
            perform(keep) { loadCatalog(it) }
            return
        }
        perform(keep) { token ->
            if (renew) {
                val exports = port.exports(location.source.id)
                checkCurrent(token)
                takeExports(location.source, exports)
            }
            load(token, folder ?: location)
        }
    }

    private fun takeExports(source: CloudFileSource, exports: List<CloudFileExport>) {
        catalog = if (catalog.any { it.source.id == source.id }) {
            catalog.map { if (it.source.id == source.id) CloudCatalogRow(it.source, exports) else it }
        } else catalog + CloudCatalogRow(source, exports)
        CloudFileHandoff.retain(app, source.id, exports.map { it.id }.toSet())
        val location = folder?.takeIf { it.source.id == source.id } ?: return
        // Without it the next listing says what happened to the share.
        val now = exports.firstOrNull { it.id == location.export.id } ?: return
        if (now.sealed != location.export.sealed) {
            page = null
            clearSelection()
        }
        folder = location.on(now)
    }

    private fun list(location: CloudFolder) {
        if (folder != location) {
            page = null
            visitedCursors = emptySet()
            clearSelection()
            folderScroll = LazyListState()
        }
        folder = location
        // A folder the person opens ends the wait for where the terminal led.
        if (arrival?.place == null) arrival?.place = placeOf(null)
        treeRequest = null
        reloaded = false
        val ready = prefetchedHome?.takeIf { it.folder == location && it.hidden == hidden && ownerCurrent() }
        prefetchedHome = null
        if (ready != null) {
            cancel()
            issue = null
            notices = emptyList()
            show(location, ready.page)
            return
        }
        perform { load(it, location) }
    }

    // ---- coming from the terminal ----

    /** What was shown before the terminal asked for a host. */
    private class Held(
        val tab: CloudFilesTab, val device: CloudFileSource?, val folder: CloudFolder?, val page: CloudFilePage?,
        val visitedCursors: Set<String>, val selection: Set<String>, val pane: CloudPane, val folderScroll: LazyListState,
    )

    /** [place] is where the terminal led to, null while that is still loading. */
    private class Arrival(var place: List<String?>?, val held: Held?)
    private var arrival: Arrival? = null

    private fun placeOf(location: CloudFolder?): List<String?> =
        if (location == null) emptyList() else listOf(location.source.id, location.export.id) + location.crumbs.map { it.id }

    /**
     * Shows the folder [directory] of this host, or its start view if no export holds it. [keep]:
     * [restoreHeld] leads back to what is shown now. An open text or question stays as it is.
     */
    fun openHost(sourceId: String, directory: String?, keep: Boolean) {
        if (editor != null || question != null) return
        val held = arrival?.held ?: if (keep && arrival == null) {
            Held(tab, device, folder, page, visitedCursors, selection, pane, folderScroll)
        } else null
        val visit = Arrival(null, held)
        arrival = visit
        pane = CloudPane.Files
        clearSelection()
        // Nothing of another host may be touched by what happens to this one.
        tab = CloudFilesTab.Devices
        device = null
        folder = null
        page = null
        visitedCursors = emptySet()
        pageFailed = false
        treeRequest = null
        reloaded = false
        perform { token ->
            val source = port.sources().firstOrNull { it.id == sourceId }
            checkCurrent(token)
            if (source == null) {
                say(CloudNotice(R.string.cloud_terminal_files_host_unknown))
                loadCatalog(token)
                visit.place = placeOf(null)
                return@perform
            }
            val exports = try {
                port.exports(source.id)
            } catch (failure: Exception) {
                val reason = failure.cloudIssue()
                checkCurrent(token)
                loadCatalog(token)
                issue = reason
                visit.place = placeOf(null)
                return@perform
            }
            checkCurrent(token)
            takeExports(source, exports)
            if (exports.isNotEmpty()) knownShared += source.id
            val shown = directory != null && showDirectory(token, source, exports, directory)
            if (!shown) {
                device = source
                val home = homeExport(CloudCatalogRow(source, exports))
                // Recorded before loading: a failure or a pause must not leave the place open.
                visit.place = placeOf(null)
                if (home != null) load(token, CloudFolder(source, home))
                else {
                    folder = null
                    page = null
                }
            }
            device = source
            visit.place = placeOf(folder)
        }
    }

    /** False: no export holds [directory], or it cannot be listed. */
    private suspend fun showDirectory(
        token: Any, source: CloudFileSource, exports: List<CloudFileExport>, directory: String,
    ): Boolean {
        val (export, rest) = cloudCoveringExport(exports, directory) ?: return false
        return try {
            val target = if (export.sealed) {
                CloudFolder(source, export).at(rest.joinToString("/").ifEmpty { null })
            } else walk(token, CloudFolder(source, export), rest) ?: return false
            load(token, target)
            true
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            checkCurrent(token)
            false
        }
    }

    /** References of this export are opaque, so each part has to be found in its listing. */
    private suspend fun walk(token: Any, root: CloudFolder, parts: List<String>): CloudFolder? {
        var location = root
        for (part in parts) {
            var cursor: String? = null
            val seen = mutableSetOf<String>()
            var found: CloudFileEntry? = null
            while (found == null) {
                val result = port.directory(location.source.id, location.export, location.crumbs.last().id, true, cursor)
                checkCurrent(token)
                found = result.entries.firstOrNull { it.isDirectory && it.addressable && it.label == part }
                cursor = result.nextCursor
                if (cursor == null || !seen.add(cursor)) break
            }
            location = location.child(found ?: return null) ?: return null
        }
        return location
    }

    /** Back to what was shown before the terminal led here. False: there is nothing to go back to. */
    fun restoreHeld(): Boolean {
        val held = arrival?.held ?: return false
        cancel()
        tab = held.tab
        device = held.device
        folder = held.folder
        page = held.page
        visitedCursors = held.visitedCursors
        selection = held.selection
        pane = held.pane
        folderScroll = held.folderScroll
        pageFailed = false
        issue = null
        notices = emptyList()
        arrival = null
        if (folder != null && page == null) refresh()
        return true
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
        if (!entry.addressable || !known(entry)) return
        if (pane is CloudPane.Search) {
            pane = CloudPane.Files
            if (entry.isDirectory) list(location.at(entry.reference))
        } else location.child(entry)?.let { list(it) }
    }

    /** The folder that holds a result of the search. */
    fun showInFolder(entry: CloudFileEntry) {
        val location = folder ?: return
        if (pane !is CloudPane.Search || !known(entry)) return
        pane = CloudPane.Files
        list(location.at(cloudParentPath(entry.reference)))
    }

    fun copyPath(entry: CloudFileEntry): String? {
        val location = folder ?: return null
        val place = if (location.export.sealed && entry.addressable) location.at(cloudParentPath(entry.reference)) else location
        return place.copyPath(entry)
    }

    fun loadNextPage() {
        if (busy || pageFailed) return
        val location = folder ?: return
        val listing = page ?: return
        val next = listing.nextCursor ?: return
        perform(keep = true) { token ->
            try {
                val result = port.directory(location.source.id, location.export, location.crumbs.last().id, hidden, next)
                checkCurrent(token)
                val requested = visitedCursors + next
                page = listing.append(result, requested)
                visitedCursors = requested
            } catch (failure: Exception) {
                val reason = failure.cloudIssue()
                checkCurrent(token)
                pageFailed = true
                if (changedBelow(reason) && reloaded) {
                    issue = reason
                } else {
                    reloaded = true
                    throw failure
                }
            }
        }
    }

    fun retryNextPage() {
        if (busy) return
        pageFailed = false
        issue = null
        loadNextPage()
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
        val open = editor
        val shown = pane
        when {
            open != null -> { if (!open.back()) closeEditor() }
            shown is CloudPane.Pick && shown.folder != null -> pickUp()
            shown != CloudPane.Files -> closePane()
            selection.isNotEmpty() -> clearSelection()
            else -> {
                cancel()
                val location = folder
                // Back from where the terminal led goes back to it, not further up.
                val visit = arrival
                if (visit != null && (visit.place == null || visit.place == placeOf(location))) {
                    exit()
                    return
                }
                when {
                    location != null && hasParent -> up()
                    location != null -> { folder = null; page = null; treeRequest = null; refresh() }
                    device != null -> { device = null; refresh() }
                    tab == CloudFilesTab.Profiles -> { tab = CloudFilesTab.Devices; refresh() }
                    else -> exit()
                }
            }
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
        val owner = port.owner
        draftStore.run { eraseSource(owner, source.id) }
        loadCatalog(token)
    }

    // ---- search, trash and the list of transfers ----

    fun closePane() {
        if (pane == CloudPane.Files) return
        cancel()
        val stale = pane is CloudPane.Trash || (folder != null && page == null) || (folder == null && !catalogLoaded)
        pane = CloudPane.Files
        issue = null
        if (stale) reload(keep = false, renew = false)
    }

    fun openTransfers() {
        cancel()
        issue = null
        notices = emptyList()
        pane = CloudPane.Transfers
    }

    fun openSearch() {
        val location = folder?.takeIf { it.export.sealed } ?: return
        cancel()
        issue = null
        clearSelection()
        pane = CloudPane.Search(location)
    }

    fun search(query: String, names: Boolean, contents: Boolean) {
        val shown = pane as? CloudPane.Search ?: return
        val wanted = query.trim()
        if (busy || wanted.isEmpty() || (!names && !contents)) return
        val asked = shown.copy(query = wanted, names = names, contents = contents, found = null)
        pane = asked
        perform(pane = true) { token ->
            val location = asked.folder
            // One request with both would only find files that match in both ways.
            val parts = buildList {
                if (contents) add(port.search(location.source.id, location.export, location.crumbs.last().id, null, wanted))
                if (names) add(port.search(location.source.id, location.export, location.crumbs.last().id, wanted, null))
            }
            checkCurrent(token)
            pane = asked.copy(found = cloudFound(parts))
        }
    }

    fun openTrash() {
        val location = folder?.takeIf { it.export.access == CloudFileAccess.Writable } ?: return
        clearSelection()
        pane = CloudPane.Trash(location.source, location.export)
        loadTrash(keep = false)
    }

    fun loadTrash(keep: Boolean = false) {
        val shown = pane as? CloudPane.Trash ?: return
        perform(keep, pane = true) { token ->
            val result = port.trash(shown.source.id, shown.export, null)
            checkCurrent(token)
            pane = shown.copy(entries = result.entries, next = result.nextCursor)
        }
    }

    fun loadMoreTrash() {
        val shown = pane as? CloudPane.Trash ?: return
        val next = shown.next ?: return
        if (busy) return
        perform(keep = true, pane = true) { token ->
            val result = port.trash(shown.source.id, shown.export, next)
            checkCurrent(token)
            val known = shown.entries.orEmpty().mapTo(HashSet()) { it.trashId }
            // A page that brings nothing new would never end.
            val more = result.entries.filter { known.add(it.trashId) }
            pane = shown.copy(
                entries = shown.entries.orEmpty() + more, next = result.nextCursor?.takeIf { it != next && more.isNotEmpty() },
            )
        }
    }

    /** Devices that answered that they cannot empty the trash. */
    private val noEmptyTrash = mutableStateListOf<String>()

    fun canEmptyTrash(pane: CloudPane.Trash): Boolean =
        !pane.entries.isNullOrEmpty() && pane.source.id !in noEmptyTrash

    /** Loads the whole list first, so that the question names the exact number. */
    fun askEmptyTrash() {
        val shown = pane as? CloudPane.Trash ?: return
        if (busy || !canEmptyTrash(shown)) return
        perform(keep = true, pane = true) { token ->
            val entries = mutableListOf<MobileTrashEntry>()
            val known = HashSet<String>()
            var next: String? = null
            do {
                val result = port.trash(shown.source.id, shown.export, next)
                checkCurrent(token)
                val more = result.entries.filter { known.add(it.trashId) }
                entries += more
                next = result.nextCursor
                // Such a list would never end, and a smaller number must not be shown for it.
                if (next != null && more.isEmpty()) throw CloudFileException(CloudFileIssue.Reload)
            } while (next != null)
            pane = shown.copy(entries = entries, next = null)
            val newest = entries.firstOrNull() ?: return@perform
            val act = CloudAct.EmptyTrash(newest, entries.size)
            question = CloudQuestion.EmptyTrash(shown.export, CloudBatch(shown.source.id, listOf(act)), entries.size)
        }
    }

    // ---- the right to change something ----

    /** Asks once for everything on this device that may be allowed. */
    fun requestWriting() {
        val location = folder ?: return
        if (busy) return
        val exports = catalog.firstOrNull { it.source.id == location.source.id }?.exports.orEmpty()
            .filter { it.access == CloudFileAccess.MayAllow }
        if (exports.isEmpty()) return
        perform(leaves = false) { token ->
            val own = port.device()
            checkCurrent(token)
            writingQuestion = CloudWritingQuestion(location.source, exports, own)
        }
    }

    fun showWritingHelp() {
        val location = folder ?: return
        if (busy) return
        perform(leaves = false) { token ->
            val own = port.device()
            checkCurrent(token)
            writingHelp = CloudWritingHelp(location.export, own)
        }
    }

    fun dismissWriting() {
        writingQuestion = null
        writingHelp = null
    }

    /** Only after the person confirmed exactly [asked]. Each export is sent once and never again. */
    fun allowWriting(asked: CloudWritingQuestion) {
        if (writingQuestion !== asked || working) return
        writingQuestion = null
        startWork(after = { reload(keep = true, renew = true) }) {
            for (export in asked.exports) {
                try {
                    port.allowWriting(asked.source.id, export)
                } catch (failure: Exception) {
                    val reason = failure.cloudIssue()
                    issue = reason
                    // Withdrawn on the host for this one. The others can still be allowed.
                    if (reason != CloudFileIssue.NotWritable) break
                }
            }
            val exports = port.exports(asked.source.id)
            takeExports(asked.source, exports)
            val allowed = asked.exports.all { export ->
                exports.any { it.id == export.id && it.access == CloudFileAccess.Writable }
            }
            if (allowed) {
                issue = null
                say(CloudNotice(R.string.cloud_edit_allowed))
            }
        }
    }

    // ---- changes ----

    private fun startWork(canStop: Boolean = false, after: () -> Unit = {}, block: suspend () -> Unit) {
        if (working || closed || !ownerCurrent()) return
        cancel()
        issue = null
        notices = emptyList()
        working = true
        stoppable = canStop
        work = scope.launch {
            try {
                block()
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (failure: Exception) {
                issue = failure.cloudIssue()
            } finally {
                working = false
                stoppable = false
            }
            if (!closed) after()
        }
    }

    private fun writableFolder(): CloudFolder? = folder?.takeIf { it.export.access == CloudFileAccess.Writable }

    private fun target(location: CloudFolder, path: String) = MobileFilePath(location.export.id, path)

    fun createFile(name: String) = create(name, MobileFileOperation.CreateFile(""))
    fun createFolder(name: String) = create(name, MobileFileOperation.CreateFolder)

    private fun create(name: String, operation: MobileFileOperation) {
        val location = writableFolder() ?: return
        val exact = cloudRemoteName(name)
        if (exact == null) {
            issue = CloudFileIssue.Invalid
            return
        }
        val path = cloudPath(location.crumbs.last().id, exact)
        carryOut(CloudBatch(location.source.id, listOf(CloudAct.Change(target(location, path), MobileExpectedFile.Absent, operation))))
    }

    private fun changeOf(location: CloudFolder, entry: CloudFileEntry, operation: MobileFileOperation) = CloudAct.Change(
        target(location, entry.reference), MobileExpectedFile.Revision(entry.revision, null), operation,
    )

    fun rename(entry: CloudFileEntry, name: String) {
        val location = writableFolder() ?: return
        if (!entry.addressable || !known(entry) || name == entry.label) return
        val exact = cloudRemoteName(name)
        if (exact == null) {
            issue = CloudFileIssue.Invalid
            return
        }
        carryOut(CloudBatch(location.source.id, listOf(changeOf(location, entry, MobileFileOperation.Rename(exact)))))
    }

    fun delete(entries: List<CloudFileEntry>) {
        val location = writableFolder() ?: return
        if (entries.isEmpty() || entries.any { !it.addressable || !known(it) }) return
        val delete = MobileFileOperation.Delete(permanent = false, includeHidden = false)
        carryOut(CloudBatch(location.source.id, entries.map { changeOf(location, it, delete) }))
    }

    fun restore(entry: MobileTrashEntry) = trashAct(CloudAct.Restore(entry))
    fun purge(entry: MobileTrashEntry) = trashAct(CloudAct.Purge(entry))

    private fun trashAct(act: CloudAct) {
        val shown = pane as? CloudPane.Trash ?: return
        carryOut(CloudBatch(shown.source.id, listOf(act)))
    }

    /** [again] is sent unchanged in place of the first act. Every other act gets an ID of its own. */
    private fun carryOut(batch: CloudBatch, again: CloudSend? = null) {
        var renew = false
        var created: MobileFilePath? = null
        startWork(after = { afterChange(renew, created) }) {
            var left = batch
            var repeated = again
            var result: MobileFileChangeResult? = null
            while (left.acts.isNotEmpty()) {
                val send = repeated ?: CloudSend(port.newChangeId(left.source), left.acts.first())
                val asked = repeated != null
                repeated = null
                try {
                    result = transmit(left.source, send)
                } catch (failure: Exception) {
                    renew = refused(left, send, asked, failure)
                    return@startWork
                }
                forget(send.act)
                left = left.copy(acts = left.acts.drop(1))
            }
            clearSelection()
            val last = batch.acts.last()
            val done = result ?: return@startWork
            changed(last, done)?.let { say(CloudNotice(it)) }
            if (last is CloudAct.Change && last.operation is MobileFileOperation.CreateFile) created = done.target ?: last.target
        }
    }

    private suspend fun transmit(source: String, send: CloudSend): MobileFileChangeResult = when (val act = send.act) {
        is CloudAct.Change -> port.change(source, MobileFileChange(send.id, act.target, act.expected, act.operation))
        is CloudAct.Restore -> port.restore(source, send.id, act.entry, act.to)
        is CloudAct.Purge -> port.purge(source, send.id, act.entry)
        is CloudAct.EmptyTrash -> port.emptyTrash(source, send.id, act.newest, act.count)
    }

    /** Returns whether the right to write has to be read again. */
    private fun refused(batch: CloudBatch, send: CloudSend, again: Boolean, failure: Exception): Boolean {
        val reason = failure.cloudIssue()
        if (send.act is CloudAct.EmptyTrash && reason == CloudFileIssue.Unsupported) {
            // An older host does not know this request, so it has never done it either.
            if (batch.source !in noEmptyTrash) noEmptyTrash += batch.source
            question = null
            say(CloudNotice(R.string.cloud_edit_empty_trash_unsupported))
            return false
        }
        val next = if (again && !cloudAnswersRepeat(reason)) CloudChangeNext.AskAgain else cloudChangeNext(reason)
        if (batch.total > 1) say(CloudNotice(R.string.cloud_edit_batch_stopped, listOf(batch.done, batch.total)))
        val ask = when (next) {
            CloudChangeNext.AskHidden -> batch.first { it }?.let { CloudQuestion.Hidden(it, (failure as? CloudFileException)?.count ?: 0) }
            CloudChangeNext.AskPermanent -> batch.first { it }?.let { CloudQuestion.Permanent(it) }
            CloudChangeNext.AskAgain -> CloudQuestion.Again(batch, send, reason)
            CloudChangeNext.Reload, CloudChangeNext.LookOnly, CloudChangeNext.RefreshAccess, CloudChangeNext.Stop -> {
                val taken = (send.act as? CloudAct.Restore)?.takeIf { reason == CloudFileIssue.Exists }
                taken?.let { act ->
                    val path = act.entry.origin.path
                    val number = if (act.to == null) 2 else restoredNumber(path, act.to) + 1
                    CloudQuestion.RestoreAs(batch, numberedPath(path, number))
                }
            }
        }
        question = ask
        issue = if (ask == null) reason else null
        return next == CloudChangeNext.RefreshAccess
    }

    private fun numberedPath(path: String, number: Int): String =
        cloudPath(cloudParentPath(path), cloudNumberedName(path.substringAfterLast('/'), number))

    private fun restoredNumber(path: String, tried: String): Int =
        generateSequence(2) { it + 1 }.take(1000).firstOrNull { numberedPath(path, it) == tried } ?: 2

    /** A result of the search that is gone or has another name must not be offered any more. */
    private fun forget(act: CloudAct) {
        val shown = pane as? CloudPane.Search ?: return
        val found = shown.found ?: return
        val path = act.path
        pane = shown.copy(found = found.copy(matches = found.matches.filterNot { it.path == path || it.path.startsWith("$path/") }))
    }

    private fun changed(act: CloudAct, result: MobileFileChangeResult): Int? = when (act) {
        is CloudAct.Restore -> R.string.cloud_edit_restored
        is CloudAct.Purge -> R.string.cloud_edit_deleted
        is CloudAct.EmptyTrash -> R.string.cloud_edit_empty_trash_done
        is CloudAct.Change -> when (act.operation) {
            is MobileFileOperation.CreateFile, is MobileFileOperation.EditText -> null
            is MobileFileOperation.CreateFolder -> R.string.cloud_edit_folder_created
            is MobileFileOperation.Rename -> R.string.cloud_edit_renamed
            is MobileFileOperation.Move -> R.string.cloud_edit_moved
            is MobileFileOperation.Delete ->
                if (result.trashId != null) R.string.cloud_edit_trashed else R.string.cloud_edit_deleted
        }
    }

    private fun afterChange(renew: Boolean, created: MobileFilePath?) {
        val location = folder
        if (created != null && location?.export?.id == created.export) {
            openEditor(location.source, location.export, created.path)
            return
        }
        if (pane is CloudPane.Trash) loadTrash(keep = true)
        else if (location != null) reload(keep = true, renew = renew)
    }

    fun dismissQuestion() {
        val open = question ?: return
        question = null
        if (open is CloudQuestion.Again) issue = CloudFileIssue.OutcomeUnknown
    }

    /** The person agreed to [asked]. */
    fun answer(asked: CloudQuestion) {
        if (question !== asked || working) return
        question = null
        when (asked) {
            is CloudQuestion.Hidden -> asked.batch.first { it.copy(includeHidden = true) }?.let { carryOut(it) }
            is CloudQuestion.Permanent -> asked.batch.first { it.copy(permanent = true) }?.let { carryOut(it) }
            is CloudQuestion.Again -> carryOut(asked.batch, asked.send)
            is CloudQuestion.EmptyTrash -> carryOut(asked.batch)
            is CloudQuestion.RestoreAs -> {
                val act = asked.batch.acts.first() as? CloudAct.Restore ?: return
                carryOut(asked.batch.copy(acts = listOf(act.copy(to = asked.to))))
            }
        }
    }

    // ---- choosing a folder ----

    /** Whether another device is there at all. The picker says if none of them can be written to. */
    val otherHosts: Boolean get() = folder?.let { at -> catalog.any { it.source.id != at.source.id } } == true
    val copyTargets: List<CloudCatalogRow> get() = catalog.filter { it.source.id != (pane as? CloudPane.Pick)?.from?.source?.id }
        .map { row -> row.copy(exports = row.exports.filter { it.access == CloudFileAccess.Writable }) }
        .filter { it.exports.isNotEmpty() }

    fun beginMove(entries: List<CloudFileEntry>) {
        val location = writableFolder() ?: return
        if (busy || entries.isEmpty() || entries.any { !it.addressable || !known(it) }) return
        // Results of a search can lie anywhere, so their choice starts at the top.
        val start = if (pane is CloudPane.Search) location.at(null) else location
        pane = CloudPane.Pick(copy = false, from = location, entries = entries)
        pick(start)
    }

    fun beginCopy(entries: List<CloudFileEntry>) {
        val location = folder?.takeIf { it.export.sealed } ?: return
        if (busy || entries.isEmpty() || entries.any { !it.addressable || !known(it) }) return
        issue = null
        pane = CloudPane.Pick(copy = true, from = location, entries = entries)
    }

    fun pick(source: CloudFileSource, export: CloudFileExport) = pick(CloudFolder(source, export))
    fun pick(entry: CloudFileEntry) {
        val shown = pane as? CloudPane.Pick ?: return
        if (entry in shown.folders) shown.folder?.child(entry)?.let { pick(it) }
    }

    private fun pick(location: CloudFolder) {
        val shown = pane as? CloudPane.Pick ?: return
        if (location.export.access != CloudFileAccess.Writable) return
        val asked = shown.copy(folder = location, page = null)
        pane = asked
        perform(pane = true) { token ->
            val result = port.directory(location.source.id, location.export, location.crumbs.last().id, hidden, null)
            checkCurrent(token)
            pane = asked.copy(page = result)
        }
    }

    fun pickMore() {
        val shown = pane as? CloudPane.Pick ?: return
        val location = shown.folder ?: return
        val listing = shown.page ?: return
        val next = listing.nextCursor ?: return
        if (busy) return
        perform(keep = true, pane = true) { token ->
            val result = port.directory(location.source.id, location.export, location.crumbs.last().id, hidden, next)
            checkCurrent(token)
            pane = shown.copy(page = listing.append(result, setOf(next)))
        }
    }

    fun pickAgain() {
        (pane as? CloudPane.Pick)?.folder?.let { pick(it) }
    }

    private fun pickUp() {
        val shown = pane as? CloudPane.Pick ?: return
        val above = shown.folder?.let { it.ancestor(it.crumbs.lastIndex - 1) }
        when {
            above != null -> pick(above)
            shown.copy -> {
                cancel()
                issue = null
                pane = shown.copy(folder = null, page = null)
            }
            else -> closePane()
        }
    }

    /** Whether the chosen folder can take the entries. */
    fun pickFits(shown: CloudPane.Pick): Boolean {
        val location = shown.folder ?: return false
        return shown.copy || cloudMoveFits(shown.entries, location.crumbs.last().id)
    }

    fun finishPick() {
        val shown = pane as? CloudPane.Pick ?: return
        val location = shown.folder ?: return
        if (busy || shown.page == null || !pickFits(shown)) return
        val to = location.crumbs.last().id
        if (!shown.copy) {
            pane = CloudPane.Files
            carryOut(CloudBatch(shown.from.source.id, shown.entries.map {
                changeOf(shown.from, it, MobileFileOperation.Move(cloudPath(to, it.label)))
            }))
            return
        }
        startTransfer {
            val trees = trees(shown.from, shown.entries)
            transfers().copy(
                cloudCopyPlan(
                    shown.from.source.id to shown.from.export.id, location.source.id to location.export.id, to,
                    cloudTransferName(shown.from, shown.entries), shown.entries, trees,
                ),
            )
            pane = CloudPane.Files
            trees
        }
    }

    // ---- transfers that go on without this screen ----

    val transferStatus get() = port.transfers.status
    val wifiOnly get() = port.transfers.wifiOnly
    fun setWifiOnly(value: Boolean) = port.transfers.setWifiOnly(value)

    /** They do not belong to this visit, so its end has to be checked before each use. */
    private fun transfers(): CloudTransfers {
        if (closed || !ownerCurrent()) throw CloudFileException(CloudFileIssue.Revoked)
        return port.transfers
    }

    private suspend fun trees(location: CloudFolder, entries: List<CloudFileEntry>): Map<String, MobileFolderFiles> =
        entries.filter { it.isDirectory }.associate { it.reference to port.tree(location.source.id, target(location, it.reference)) }

    /** [block] returns the folders it read, so that missing entries are not passed over in silence. */
    private fun startTransfer(failed: suspend () -> Unit = {}, block: suspend () -> Map<String, MobileFolderFiles>) {
        startWork(canStop = true) {
            var started = false
            try {
                val trees = block()
                started = true
                clearSelection()
                val left = trees.values.any { it.leftOut || it.unreachable > 0uL }
                say(*listOfNotNull(
                    CloudNotice(R.string.cloud_edit_transfer_started, toTransfers = true),
                    if (left) CloudNotice(R.string.cloud_edit_transfer_incomplete) else null,
                ).toTypedArray())
            } finally {
                if (!started) withContext(NonCancellable) { failed() }
            }
        }
    }

    fun download(request: TreeRequest) {
        val target = request.target
        if (treeRequest !== request || target == null) return
        treeRequest = null
        if (!validDownload(request)) return
        val location = request.folder
        if (location.export.sealed) {
            startTransfer {
                transfers().keep(target, true)
                val trees = trees(location, request.entries)
                transfers().download(
                    cloudDownloadPlan(
                        location.source.id, location.export.id, target.toString(),
                        cloudTransferName(location, request.entries), request.entries, trees,
                    ),
                )
                trees
            }
            return
        }
        val includeHidden = hidden
        perform { token ->
            val tree = CloudFileTreeTarget(app, target, ownerCurrent)
            for (entry in request.entries) downloadEntry(location, entry, tree, tree.root, includeHidden, token)
            checkCurrent(token)
            clearSelection()
            say(CloudNotice(R.string.cloud_files_saved))
        }
    }

    /** Only for a sealed export. [failed] removes the new document if nothing was started. */
    fun save(request: CloudFileSave<Uri>, failed: suspend () -> Unit) {
        val uri = request.destination ?: return
        val location = request.folder
        if (!location.export.sealed || !known(request.entry)) return
        startTransfer(failed) {
            transfers().keep(uri, true)
            val entry = request.entry
            val place = transfers().document(uri)
            transfers().download(
                MobileDownload(
                    location.source.id, cloudTransferName(location, listOf(entry)), emptyList(),
                    listOf(
                        MobileDownloadFile(
                            target(location, entry.reference), entry.revision, entry.size?.toULong(), place, MobileLocalRule.KEEP_BOTH,
                        ),
                    ),
                ),
            )
            emptyMap()
        }
    }

    fun beginUpload(tree: Boolean): Boolean {
        val location = writableFolder() ?: return false
        if (busy || uploadRequest != null || !ownerCurrent()) return false
        uploadRequest = UploadRequest(location, tree)
        return true
    }

    fun receiveUpload(uris: List<Uri>) {
        val request = uploadRequest ?: return
        if (request.uris != null) return
        val usable = uris.filter { it.scheme == "content" }
        uploadRequest = if (usable.isEmpty() || !ownerCurrent() || folder != request.folder) null else request.copy(uris = usable)
    }

    fun upload(request: UploadRequest) {
        val uris = request.uris
        if (uploadRequest !== request || uris == null) return
        uploadRequest = null
        val location = request.folder
        startWork(canStop = true) {
            uris.forEach { transfers().keep(it, false) }
            val items = withContext(Dispatchers.IO) { if (request.tree) folderItems(uris.first()) else fileItems(uris) }
            val single = items.first().path.last()?.takeIf { request.tree || items.size == 1 }
            val plan = cloudUploadPlan(
                location.source.id, location.export.id, location.crumbs.last().id,
                cloudDisplayName(single ?: location.crumbs.last().name), items,
            )
            val upload = plan.upload ?: throw CloudFileException(CloudFileIssue.Invalid)
            if (plan.unusable > 0) uploadReview = UploadReview(upload, plan.unusable) else startUpload(upload)
        }
    }

    private suspend fun startUpload(upload: MobileUpload) {
        transfers().upload(upload)
        say(CloudNotice(R.string.cloud_edit_transfer_started, toTransfers = true))
    }

    fun answerUpload(review: UploadReview, start: Boolean) {
        if (uploadReview !== review) return
        uploadReview = null
        if (start) startWork(canStop = true) { startUpload(review.upload) }
    }

    /** Runs on IO. */
    private fun fileItems(uris: List<Uri>): List<CloudUploadItem> {
        val documents = AndroidCloudDocuments(app)
        return uris.map { uri ->
            val document = documents.find(uri.toString()) ?: throw TransferFileException.Gone()
            CloudUploadItem(listOf(document.name), CloudPlace.Document(uri.toString()).encode())
        }
    }

    /** Runs on IO. The chosen folder itself comes first. */
    private suspend fun folderItems(tree: Uri): List<CloudUploadItem> {
        val documents = AndroidCloudDocuments(app)
        val root = documents.root(tree.toString())
        val items = mutableListOf(CloudUploadItem(listOf(root.name)))
        val waiting = ArrayDeque(listOf(root to listOf(root.name)))
        while (waiting.isNotEmpty()) {
            val (parent, path) = waiting.removeFirst()
            if (path.size > MaxUploadDepth) throw CloudFileException(CloudFileIssue.TooMany)
            for (child in documents.children(parent)) {
                currentCoroutineContext().ensureActive()
                if (items.size >= MaxUploadEntries) throw CloudFileException(CloudFileIssue.TooMany)
                val names = path + child.name
                items += CloudUploadItem(names, if (child.directory) null else CloudPlace.Document(child.uri).encode())
                if (child.directory) waiting.addLast(child to names)
            }
        }
        return items
    }

    /** One tap in the list. */
    fun control(action: suspend (CloudTransfers) -> Unit) {
        issue = null
        scope.launch {
            try {
                action(transfers())
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (failure: Exception) {
                issue = failure.cloudIssue()
            }
        }
    }

    fun cancelTransfer(id: String) = control {
        if (it.cancel(id) == MobileCancelEnd.MAY_EXIST) say(CloudNotice(R.plurals.cloud_transfer_may_exist, listOf(1), quantity = 1))
    }

    /** Null: they cannot be read now. */
    suspend fun transferFiles(id: String): List<MobileTransferFile>? = try {
        transfers().files(id)
    } catch (cancelled: CancellationException) {
        throw cancelled
    } catch (_: Exception) {
        null
    }

    /** The place that was chosen for [transfer] is gone. The screen asks for another one. */
    fun repairPlace(transfer: MobileTransfer) {
        val kind = transfer.kind ?: return
        if (placeRequest != null || kind == MobileTransferKind.COPY) return
        control { transfers ->
            val files = transfers.files(transfer.id) ?: throw CloudFileException(CloudFileIssue.NotPossible)
            val gone = files.indices.filter {
                (files[it].state as? MobileTransferState.Failed)?.reason == MobileTransferFailure.PLACE_GONE
            }
            if (gone.isEmpty()) throw CloudFileException(CloudFileIssue.NotPossible)
            val name = files[gone.first()].name?.substringAfterLast('/') ?: transfer.name
            placeRequest = PlaceRequest(transfer.id, gone, kind, cloudLocalName(name.orEmpty()))
        }
    }

    fun placeLaunched(request: PlaceRequest) {
        if (placeRequest === request) placeRequest = request.copy(launched = true)
    }

    fun receivePlace(uri: Uri?) {
        val request = placeRequest ?: return
        placeRequest = null
        if (uri?.scheme != "content") return
        control { transfers ->
            transfers.keep(uri, request.kind == MobileTransferKind.DOWNLOAD)
            if (request.asFolder) transfers.changeFolder(request.id, uri)
            else transfers.changePlace(request.id, request.files.first(), transfers.document(uri))
        }
    }

    // ---- unsaved texts and the editor ----

    private suspend fun loadDrafts() {
        val owner = port.owner
        val found = try {
            draftStore.run { list(owner) }
        } catch (cancelled: CancellationException) {
            throw cancelled
        } catch (_: Exception) {
            null
        }
        if (closed) return
        drafts = found
        draftsUnread = found == null
    }

    fun edit(entry: CloudFileEntry) {
        val location = writableFolder() ?: return
        if (busy || !known(entry) || !entry.canEdit()) return
        clearSelection()
        openEditor(location.source, location.export, entry.reference)
    }

    /** Also without a connection: the text is on this phone. */
    fun continueDraft(item: CloudDraftItem) {
        val saved = item.head ?: return
        val row = catalog.firstOrNull { it.source.id == saved.key.source }
        openEditor(
            row?.source ?: CloudFileSource(saved.key.source, saved.sourceLabel, false),
            row?.exports?.firstOrNull { it.id == saved.key.export }
                ?: CloudFileExport(saved.key.export, "", null, CloudFileAccess.Writable),
            saved.key.path,
        )
    }

    fun discardDraft(item: CloudDraftItem) {
        val owner = port.owner
        scope.launch {
            try {
                val stored = item.head?.let { head -> draftStore.run { load(head.key) } } as? CloudDraftLoad.Found
                (stored?.draft?.pending as? CloudPending.Upload)?.transfer?.let { id ->
                    // Its private file goes with the draft.
                    try {
                        transfers().cancel(id)
                    } catch (_: MobileTransferException) {
                        // It is gone already, or the list still shows it.
                    }
                }
                draftStore.run { remove(owner, item) }
            } catch (cancelled: CancellationException) {
                throw cancelled
            } catch (failure: Exception) {
                issue = (failure as? CloudFileException)?.issue ?: CloudFileIssue.Storage
            }
            loadDrafts()
        }
    }

    private fun openEditor(source: CloudFileSource, export: CloudFileExport, path: String) {
        if (closed || !ownerCurrent() || editor != null) return
        cancel()
        issue = null
        notices = emptyList()
        editor = CloudFileEditor(
            port, draftStore, scope, { !closed && ownerCurrent() }, { Uri.fromFile(it).toString() }, source, export, path,
        ).also { it.open() }
    }

    private fun closeEditor() {
        val open = editor ?: return
        val kept = open.unsaved
        editor = null
        open.close()
        scope.launch {
            loadDrafts()
            if (kept) say(CloudNotice(R.string.cloud_edit_draft_kept))
        }
        if (folder != null) reload(keep = true, renew = false)
    }

    // ---- one file for another app ----

    fun copyText(entry: CloudFileEntry, copy: (String) -> Unit) {
        if (!entry.canCopyText()) return
        val location = folder ?: return
        if (location.export.sealed) {
            if (!entry.addressable || !known(entry)) return
            perform(leaves = false) { token ->
                val read = port.text(location.source.id, target(location, entry.reference))
                checkCurrent(token)
                // The file can have grown since it was listed.
                val size = withContext(Dispatchers.Default) { read.text.encodeToByteArray().size }
                if (!entry.copy(size = size.toLong()).canCopyText()) throw CloudFileException(CloudFileIssue.TooLarge)
                checkCurrent(token)
                copy(read.text)
            }
            return
        }
        transfer(entry) { local ->
            val text = withContext(Dispatchers.IO) { readCloudClipboardText(local.ready) }
            if (!ownerCurrent() || !CloudFileHandoff.current(local)) throw CloudFileException(CloudFileIssue.Revoked)
            copy(text)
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
            val batch = port.directory(location.source.id, location.export, entry.reference, includeHidden, cursor)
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
        if (entry.isDirectory || !entry.addressable || !known(entry)) return
        val sealed = location.export.sealed
        perform(leaves = !sealed) { token ->
            try {
                if (sealed) sealedDownload(location, entry, token, handoff)
                else verifiedDownload(location, entry, token, handoff)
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

    /** Loads a file into a private place. Unlike other transfers it ends with this screen. */
    private suspend fun sealedDownload(
        location: CloudFolder, entry: CloudFileEntry, token: Any,
        handoff: suspend (CloudFileHandoff.Reservation) -> Unit,
    ) {
        val origin = target(location, entry.reference)
        var revision = entry.revision
        val size = entry.size ?: port.stat(location.source.id, origin).let {
            revision = it.revision
            it.size?.toLong() ?: throw CloudFileException(CloudFileIssue.Unavailable)
        }
        checkCurrent(token)
        val own = currentCoroutineContext()[Job]
        // The handoff calls this while it holds its lock.
        val withdraw: () -> Unit = { scope.launch(Dispatchers.Main) { own?.cancel() } }
        var reservation: CloudFileHandoff.Reservation? = null
        var id: String? = null
        suspend fun drop() {
            val stored = id ?: return
            id = null
            try {
                port.transfers.cancel(stored)
            } catch (_: MobileTransferException) {
                // It is gone already, or the list still shows it.
            }
        }
        try {
            withContext(Dispatchers.IO) {
                reservation = CloudFileHandoff.reserveSealed(app, size, location.source.id, location.export.id, withdraw)
            }
            val local = requireNotNull(reservation)
            checkCurrent(token)
            // A transfer whose ID is lost could not be removed any more.
            withContext(NonCancellable) {
                id = transfers().download(
                    MobileDownload(
                        location.source.id, cloudTransferName(location, listOf(entry)), emptyList(),
                        listOf(
                            MobileDownloadFile(
                                origin, revision, size.toULong(), CloudPlace.View(local.ready.name).encode(), MobileLocalRule.NEW_ONLY,
                            ),
                        ),
                    ),
                )
            }
            checkCurrent(token)
            val wanted = id
            val last = port.transfers.status.first { status ->
                val now = status.transfers.firstOrNull { it.id == wanted }
                if (ticket === token) {
                    opening = now
                    val done = now?.bytesDone
                    val total = now?.bytesTotal
                    progress = if (done != null && total != null) done.toLong() to total.toLong() else null
                }
                // An unknown list says nothing about this file.
                status.loaded && (now == null || now.ended())
            }.transfers.firstOrNull { it.id == wanted }
            checkCurrent(token)
            when (val state = last?.state) {
                MobileTransferState.Done -> Unit
                is MobileTransferState.Failed -> throw CloudFileException(state.reason.issue())
                else -> throw CloudFileException(CloudFileIssue.Cancelled)
            }
            withContext(Dispatchers.IO) { CloudFileHandoff.promote(local) }
            withContext(NonCancellable) { drop() }
            checkCurrent(token)
            handoff(local)
        } finally {
            withContext(NonCancellable) {
                drop()
                reservation?.let { CloudFileHandoff.discard(it) }
            }
        }
    }
}

private const val MaxUploadEntries = 10_000
private const val MaxUploadDepth = 64

/** Several files of a download get one folder instead of one place each. */
internal val CloudFileBrowser.PlaceRequest.asFolder: Boolean
    get() = kind == MobileTransferKind.DOWNLOAD && files.size > 1
