package dev.harw.mobile

import android.content.Context
import android.net.Uri
import android.provider.DocumentsContract
import kotlinx.coroutines.Dispatchers
import kotlinx.coroutines.NonCancellable
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive
import kotlinx.coroutines.withContext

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
