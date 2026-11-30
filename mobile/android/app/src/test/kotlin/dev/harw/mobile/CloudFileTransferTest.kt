package dev.harw.mobile

import java.io.ByteArrayOutputStream
import java.security.MessageDigest
import kotlinx.coroutines.runBlocking
import org.junit.Assert.*
import org.junit.Test

class CloudFileTransferTest {
    private class Stream(override val length: Long, vararg blocks: CloudFileBlock) : CloudFileStream {
        val queue = ArrayDeque(blocks.toList())
        override suspend fun next() = queue.removeFirst()
        override fun close() {}
        override fun cancel() {}
    }
    private fun data(value: String) = CloudFileBlock.Data(value.toByteArray())
    private fun end(value: String) = CloudFileBlock.End(MessageDigest.getInstance("SHA-256").digest(value.toByteArray()))
    private fun expect(issue: CloudFileIssue, block: suspend () -> Unit) {
        val actual = assertThrows(CloudFileException::class.java) { runBlocking { block() } }
        assertEquals(issue, actual.issue)
    }

    @Test fun completesOnlyAfterDigestAndLengthAgree() = runBlocking {
        for (payload in listOf("", "hello")) {
            val blocks = if (payload.isEmpty()) arrayOf<CloudFileBlock>(end("")) else arrayOf(data("he"), data("llo"), end("hello"))
            val sink = ByteArrayOutputStream()
            val counts = mutableListOf<Long>()
            verifyCloudDownload(Stream(payload.length.toLong(), *blocks), payload.length.toLong(), sink, { true }, counts::add)
            assertEquals(payload, sink.toString("UTF-8"))
            assertEquals(if (payload.isEmpty()) emptyList<Long>() else listOf(2L, 5L), counts)
        }
    }

    @Test fun rejectsTruncationChangedBytesAndOversizedChunks() {
        for (stream in listOf(Stream(2, data("a"), end("a")), Stream(1, data("a"), end("b")))) {
            expect(CloudFileIssue.Changed) { verifyCloudDownload(stream, null, ByteArrayOutputStream(), { true }) {} }
        }
        for (stream in listOf(Stream(1, data("ab")), Stream(1, data("")), Stream(65537, CloudFileBlock.Data(ByteArray(65537))))) {
            expect(CloudFileIssue.TransferFailed) { verifyCloudDownload(stream, null, ByteArrayOutputStream(), { true }) {} }
        }
        expect(CloudFileIssue.TooLarge) {
            verifyCloudDownload(Stream(MaxCloudFileSize + 1), null, ByteArrayOutputStream(), { true }) {}
        }
        expect(CloudFileIssue.Changed) { verifyCloudDownload(Stream(1), 2, ByteArrayOutputStream(), { true }) {} }
    }

    @Test fun ownerChangeStopsBeforeAnotherRead() {
        var current = true
        val stream = Stream(2, data("a"), data("b"), end("ab"))
        expect(CloudFileIssue.Revoked) {
            verifyCloudDownload(stream, 2, ByteArrayOutputStream(), { current }) { current = false }
        }
        assertEquals(2, stream.queue.size)
    }

    @Test fun displayLabelsCannotIntroducePathOrBidiControlsAndInstallersHaveNoViewIntent() {
        assertEquals(".._books_a.pdf", cloudDisplayName("../books\\a\u202e.pdf"))
        assertEquals("file", cloudDisplayName(".."))
        assertEquals("application/pdf", cloudViewerMime("REPORT.PDF"))
        assertEquals("application/epub+zip", cloudViewerMime("book.EPUB"))
        for (name in listOf("thing.apk", "image.jpg.apk", "package.APK", "script.sh", "page.html", "vector.svg", "unknown")) {
            assertNull(cloudViewerMime(name))
        }
    }
}
