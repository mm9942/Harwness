package dev.harw.mobile

import uniffi.harw_mobile_ffi.MobileFileChange
import uniffi.harw_mobile_ffi.MobileFileChangeResult
import uniffi.harw_mobile_ffi.MobileFilePath
import uniffi.harw_mobile_ffi.MobileFileSearch
import uniffi.harw_mobile_ffi.MobileFileText
import uniffi.harw_mobile_ffi.MobileFolderFiles
import uniffi.harw_mobile_ffi.MobilePathEntry
import uniffi.harw_mobile_ffi.MobileTextChange
import uniffi.harw_mobile_ffi.MobileTextPreview
import uniffi.harw_mobile_ffi.MobileTextRebase
import uniffi.harw_mobile_ffi.MobileTrashEntry
import uniffi.harw_mobile_ffi.MobileTrashPage

/**
 * Only the adapter sees profile credentials, transport handles and native error details.
 * Everything from [text] on needs an export that is [CloudFileExport.sealed]. There
 * [CloudFileIssue.Locked] and [CloudFileIssue.Unsupported] are no answer to what was sent before.
 */
internal interface CloudFilesSources : AutoCloseable {
    /** They go on after this visit. */
    val transfers: CloudTransfers
    /** This device with its active profile. Unsaved texts belong to it. */
    val owner: String
    /** This phone, as the owner of a host has to name it there. */
    suspend fun device(): CloudFileDevice
    suspend fun sources(): List<CloudFileSource>
    suspend fun addProfile(document: String)
    suspend fun forget(sourceId: String)
    suspend fun exports(sourceId: String): List<CloudFileExport>
    suspend fun directory(
        sourceId: String, export: CloudFileExport, directory: String?, hidden: Boolean, cursor: String?,
    ): CloudFilePage
    suspend fun open(sourceId: String, exportId: String, entry: String, revision: String): CloudFileStream

    /** The host answers [CloudFileIssue.Changed] for every path that it cannot open. */
    suspend fun text(sourceId: String, path: MobileFilePath): MobileFileText
    suspend fun stat(sourceId: String, path: MobileFilePath): MobilePathEntry
    suspend fun search(
        sourceId: String, export: CloudFileExport, path: String?, name: String?, text: String?,
    ): MobileFileSearch
    suspend fun trash(sourceId: String, export: CloudFileExport, after: String?): MobileTrashPage
    /** Everything below a folder. */
    suspend fun tree(sourceId: String, path: MobileFilePath): MobileFolderFiles

    /**
     * Sends one change. After [CloudFileIssue.Unanswered] only the identical change may be sent
     * again, after [CloudFileIssue.OutcomeUnknown] and [CloudFileIssue.Conflict] nothing may.
     */
    suspend fun change(sourceId: String, change: MobileFileChange): MobileFileChangeResult
    suspend fun restore(sourceId: String, changeId: String, entry: MobileTrashEntry, to: String?): MobileFileChangeResult
    suspend fun purge(sourceId: String, changeId: String, entry: MobileTrashEntry): MobileFileChangeResult
    /** Deletes [newest] and everything older in the trash of its export, if these are exactly [count] entries. */
    suspend fun emptyTrash(sourceId: String, changeId: String, newest: MobileTrashEntry, count: Int): MobileFileChangeResult
    /** Only after a person's own confirmation, and once for each. */
    suspend fun allowWriting(sourceId: String, export: CloudFileExport)
    suspend fun newChangeId(sourceId: String): String

    suspend fun preview(sourceId: String, old: String, new: String): MobileTextPreview
    /** [CloudFileIssue.TooLarge]: the new text has to be uploaded. */
    suspend fun smallest(sourceId: String, old: String, new: String): MobileTextChange
    suspend fun rebase(sourceId: String, base: String, mine: String, theirs: String): MobileTextRebase
}

/** [fingerprint] is what the command on the host expects behind the device. */
internal data class CloudFileDevice(val id: String, val fingerprint: String)

/** What this phone may do in an export. */
internal enum class CloudFileAccess {
    /** The host only offers reading. */
    OldHost,
    /** The keys cannot be opened now. Nothing is known about the host, so it is not called old. */
    Limited,
    ReadOnly,
    /** The person may be asked to allow writing. */
    MayAllow,
    Writable,
}

internal data class CloudFileSource(val id: String, val label: String, val removable: Boolean)
internal data class CloudFileExport(
    val id: String, val label: String, val absolutePath: String? = null,
    val access: CloudFileAccess = CloudFileAccess.OldHost,
) {
    /** References are paths and [CloudFileEntry.label] is the exact name. Otherwise both are opaque. */
    val sealed: Boolean get() = access != CloudFileAccess.OldHost && access != CloudFileAccess.Limited
}

/** Not [addressable]: the name can only be displayed, and [reference] must never be sent. */
internal data class CloudFileEntry(
    val reference: String, val label: String, val isDirectory: Boolean, val size: Long?, val revision: String,
    val addressable: Boolean = true,
)
internal const val MaxCloudDirectoryEntries = 4096

/** [leftOut]: the host withheld names. [concealed]: this phone does not show the hidden ones. */
internal data class CloudFilePage(
    val entries: List<CloudFileEntry>, val nextCursor: String?, val leftOut: Boolean = false, val concealed: Boolean = false,
) {
    fun append(page: CloudFilePage, visited: Set<String>): CloudFilePage {
        if (entries.size + page.entries.size > MaxCloudDirectoryEntries) throw CloudFileException(CloudFileIssue.TooLarge)
        val known = entries.mapTo(HashSet()) { it.reference }
        if (page.nextCursor?.let(visited::contains) == true || page.entries.any { !known.add(it.reference) }) {
            throw CloudFileException(CloudFileIssue.Changed)
        }
        return CloudFilePage(
            entries + page.entries, page.nextCursor, leftOut || page.leftOut, concealed || page.concealed,
        )
    }
}

internal interface CloudFileStream : AutoCloseable {
    val length: Long
    /** Final digest is supplied only after a successful, authenticated end of stream. */
    suspend fun next(): CloudFileBlock
    /** Thread-safe and nonblocking. Also closes a pending read. */
    fun cancel()
}
internal sealed interface CloudFileBlock {
    data class Data(val bytes: ByteArray) : CloudFileBlock
    data class End(val sha256: ByteArray) : CloudFileBlock
}
internal enum class CloudFileIssue {
    Offline, OnionRequired, IdentityChanged, Unsupported, NotShared, Revoked, Changed, TooLarge,
    TransferFailed, Storage, NoViewer, InvalidProfile, Cancelled,
    Busy, NotWritable, Exists, NotEmpty, NoSpace, PatchMismatch, CannotKeepAttributes, HoldsPrivatePath,
    HiddenContent, NoTrash, OutcomeUnknown, Conflict, Unavailable, Unanswered, Locked, VisitRefused, Invalid, Reload,
    /** A protected name or an impossible kind in a change. */
    NotAllowedHere,
    NotText, PlaceGone, HostsUnknown, TransferStore, TooMany, NotPossible,
}

/** [count] belongs to [CloudFileIssue.HiddenContent] and is the line of [CloudFileIssue.PatchMismatch]. */
internal class CloudFileException(val issue: CloudFileIssue, val count: Long? = null) : Exception(issue.name)
