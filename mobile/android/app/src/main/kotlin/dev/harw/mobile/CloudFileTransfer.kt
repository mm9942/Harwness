package dev.harw.mobile

import java.io.OutputStream
import java.security.MessageDigest
import java.util.Locale
import kotlinx.coroutines.currentCoroutineContext
import kotlinx.coroutines.ensureActive

internal const val MaxCloudFileSize = 256L * 1024 * 1024
/** For files that arrive through the sealed channel, which are never held in memory. */
internal const val MaxSealedFileSize = 64L * 1024 * 1024 * 1024
private const val MaxCloudClipboardBytes = 256 * 1024
private val cloudTextExtensions = setOf("conf", "ini", "json", "kt", "py", "rs", "sh", "toml", "xml", "yaml", "yml")

internal fun CloudFileEntry.canCopyText(): Boolean =
    !isDirectory && (size ?: Long.MAX_VALUE) in 0..MaxCloudClipboardBytes.toLong() &&
        (cloudViewerMime(label)?.startsWith("text/") == true ||
            label.substringAfterLast('.', "").lowercase(Locale.ROOT) in cloudTextExtensions)

internal fun readCloudClipboardText(file: java.io.File): String {
    if (file.length() > MaxCloudClipboardBytes) throw CloudFileException(CloudFileIssue.TooLarge)
    return try {
        Charsets.UTF_8.newDecoder().decode(java.nio.ByteBuffer.wrap(file.readBytes())).toString()
    } catch (_: java.nio.charset.CharacterCodingException) {
        throw CloudFileException(CloudFileIssue.TransferFailed)
    }
}

/** Remote labels are presentation only, including when passed to a document provider. */
internal fun cloudDisplayName(label: String): String = label.asSequence()
    .filterNot { it.isISOControl() || Character.getType(it) == Character.FORMAT.toInt() }
    .map { if (it == '/' || it == '\\') '_' else it }
    .take(150).joinToString("").trim().takeUnless { it.isEmpty() || it == "." || it == ".." } ?: "file"

internal fun cloudViewerMime(name: String): String? = when (name.substringAfterLast('.', "").lowercase(Locale.ROOT)) {
    "pdf" -> "application/pdf"
    "epub" -> "application/epub+zip"
    "txt", "log", "md", "csv" -> "text/plain"
    "png" -> "image/png"
    "jpg", "jpeg" -> "image/jpeg"
    "webp" -> "image/webp"
    "gif" -> "image/gif"
    "mp3" -> "audio/mpeg"
    "flac" -> "audio/flac"
    "ogg" -> "audio/ogg"
    "wav" -> "audio/wav"
    "m4a" -> "audio/mp4"
    "mp4" -> "video/mp4"
    "webm" -> "video/webm"
    "mkv" -> "video/x-matroska"
    "docx" -> "application/vnd.openxmlformats-officedocument.wordprocessingml.document"
    "xlsx" -> "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet"
    "pptx" -> "application/vnd.openxmlformats-officedocument.presentationml.presentation"
    "odt" -> "application/vnd.oasis.opendocument.text"
    "ods" -> "application/vnd.oasis.opendocument.spreadsheet"
    else -> null
}

/** The digest covers exactly the bytes written. Only an authenticated End may complete a transfer. */
internal suspend fun verifyCloudDownload(
    stream: CloudFileStream, expectedSize: Long?, output: OutputStream,
    current: () -> Boolean, progress: (Long) -> Unit,
) {
    val limit = stream.length
    if (limit !in 0..MaxCloudFileSize) throw CloudFileException(CloudFileIssue.TooLarge)
    if (expectedSize != null && expectedSize != limit) throw CloudFileException(CloudFileIssue.Changed)
    val digest = MessageDigest.getInstance("SHA-256")
    var total = 0L
    while (true) {
        currentCoroutineContext().ensureActive()
        if (!current()) throw CloudFileException(CloudFileIssue.Revoked)
        val block = stream.next()
        when (block) {
            is CloudFileBlock.Data -> {
                val bytes = block.bytes
                if (bytes.isEmpty() || bytes.size > 64 * 1024 || bytes.size > limit - total) {
                    throw CloudFileException(CloudFileIssue.TransferFailed)
                }
                output.write(bytes)
                digest.update(bytes)
                total += bytes.size
                progress(total)
            }
            is CloudFileBlock.End -> {
                if (total != limit || !MessageDigest.isEqual(block.sha256, digest.digest())) {
                    throw CloudFileException(CloudFileIssue.Changed)
                }
                if (!current()) throw CloudFileException(CloudFileIssue.Revoked)
                return
            }
        }
    }
}
