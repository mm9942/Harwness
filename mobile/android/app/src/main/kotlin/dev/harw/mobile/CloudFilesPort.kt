package dev.harw.mobile

/** Only the adapter sees profile credentials, transport handles and native error details. */
internal interface CloudFilesSources : AutoCloseable {
    suspend fun sources(): List<CloudFileSource>
    suspend fun addProfile(document: String)
    suspend fun forget(sourceId: String)
    suspend fun exports(sourceId: String): List<CloudFileExport>
    suspend fun directory(
        sourceId: String, exportId: String, directory: String?, hidden: Boolean, cursor: String?,
    ): CloudFilePage
    suspend fun open(sourceId: String, exportId: String, entry: String, revision: String): CloudFileStream
}

internal data class CloudFileSource(val id: String, val label: String, val removable: Boolean)
internal data class CloudFileExport(val id: String, val label: String)
internal data class CloudFileEntry(
    val reference: String, val label: String, val isDirectory: Boolean, val size: Long?, val revision: String,
)
internal data class CloudFilePage(val entries: List<CloudFileEntry>, val nextCursor: String?)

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
}
internal class CloudFileException(val issue: CloudFileIssue) : Exception(issue.name)
