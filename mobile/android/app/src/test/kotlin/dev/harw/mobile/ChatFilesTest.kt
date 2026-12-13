package dev.harw.mobile

import androidx.lifecycle.SavedStateHandle
import java.io.ByteArrayInputStream
import java.io.ByteArrayOutputStream
import java.io.File
import java.nio.file.Files
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import kotlinx.coroutines.runBlocking
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileChatFile

class ChatFilesTest {
    @Test fun copiesAllByteValuesAcrossChunksAndAcceptsAnEmptyFile() {
        val bytes = ByteArray(180_413) { it.toByte() }
        for (source in listOf(bytes, byteArrayOf())) {
            val out = ByteArrayOutputStream()
            val copied = copyChatFile(ByteArrayInputStream(source), out, source.size.toLong()) {}
            assertEquals(source.size.toLong(), copied)
            assertArrayEquals(source, out.toByteArray())
        }
    }

    @Test fun unknownProviderSizeCannotBypassTheByteLimit() {
        val out = ByteArrayOutputStream()
        assertThrows(IllegalArgumentException::class.java) {
            copyChatFile(ByteArray(70_000).inputStream(), out, 66_000) {}
        }
        assertTrue(out.size() <= 66_000)
    }

    @Test fun revokedCopyStopsBeforeWritingAnotherChunk() {
        val out = ByteArrayOutputStream()
        var checks = 0
        assertThrows(IllegalStateException::class.java) {
            copyChatFile(ByteArray(256_000).inputStream(), out, MaxChatFileBytes) { check(++checks < 2) }
        }
        assertEquals(64 * 1024, out.size())
    }

    @Test fun fileOnlySendRequiresEveryFileReadyInTheSelectedGeneration() {
        val file = DraftChatFile("id", "content://docs/1", "sample.apk", "application/octet-stream",
            2L, 3L, File("private-copy"), ChatFilePhase.Ready)
        assertTrue(listOf(file).readyFor(3L))
        assertFalse(listOf(file).readyFor(4L))
        assertFalse(listOf(file.copy(localCopy = null)).readyFor(3L))
        for (phase in listOf(ChatFilePhase.Reading, ChatFilePhase.Failed, ChatFilePhase.Uploading)) {
            assertFalse(listOf(file, file.copy(id = "other", phase = phase)).readyFor(3L))
        }
    }

    @Test fun sameSessionIdHasSeparateLocalCloudAndPendingDraftSlots() {
        val local = ChatFileOwner(true, null, null)
        val cloud = ChatFileOwner(false, null, "phone")
        val slots = setOf(ChatFileSlot(local, "s"), ChatFileSlot(cloud, "s"), ChatFileSlot(local, "s", newChat = true))
        assertEquals(3, slots.size)
    }

    @Test fun fileOnlyFirstMessageWaitsForTheOwnerThatCreatedTheSession() {
        val window = HarwWindowModel(SavedStateHandle())
        val local = ChatFileSlot(ChatFileOwner(true, null, "phone"), "same-id")
        val cloud = ChatFileSlot(ChatFileOwner(false, null, "phone"), "same-id")
        window.queueFirstMessage(cloud, "", emptyList())
        assertNull(window.takeFirstMessage(local))
        assertEquals("", window.takeFirstMessage(cloud))
        assertNull(window.firstMessage(cloud))
    }

    @Test fun firstLocalPromptRemainsInItsOwnComposerAfterReopeningAndCloudProfileReset() {
        val window = HarwWindowModel(SavedStateHandle())
        val local = ChatFileSlot(ChatFileOwner(true, null, "phone"), "shared-test-id")
        val before = ChatFileSlot(ChatFileOwner(false, null, "phone", SessionProfileVisit("first", 1L)), local.id)
        val after = before.copy(owner = before.owner.copy(visit = SessionProfileVisit("second", 2L)))
        window.useProfile("first")
        window.select(local.id)
        window.selectProject("local-project")
        window.queueFirstMessage(local, "First local prompt", emptyList())
        window.queueFirstMessage(before, "First cloud prompt", emptyList())

        assertEquals("First local prompt", window.takeFirstMessage(local))
        assertEquals("First cloud prompt", window.takeFirstMessage(before))
        assertNull(window.takeFirstMessage(local))
        assertEquals("First local prompt", window.draft(local).text)
        assertEquals("First cloud prompt", window.draft(before).text)
        assertEquals("", window.draft(after).text)

        window.select(null)
        window.select(local.id)
        assertEquals("First local prompt", window.draft(local).text)
        assertTrue(window.observeSessionReset(2L, keepLocalSession = true))
        window.useProfile("second", requirePrior = true, keepLocalSession = true)
        assertEquals(local.id, window.sessionId)
        assertEquals("local-project", window.projectKey)
        assertEquals("First local prompt", window.draft(local).text)
        assertEquals("", window.draft(before).text)
        assertEquals("", window.draft(after).text)
    }

    @Test fun closingANewChatKeepsTextOnlyOnItsOwnBackend() {
        val window = HarwWindowModel(SavedStateHandle())
        window.openNewChat(local = false, projectKey = null)
        window.newChatEdit("Cloud draft")
        window.closeNewChat()
        window.openNewChat(local = true, projectKey = null)
        assertEquals("", window.newChat?.text)
        window.newChatEdit("Local draft")
        window.closeNewChat()
        window.observeSessionReset(2L, keepLocalSession = true)

        window.openNewChat(local = false, projectKey = null)
        assertEquals("", window.newChat?.text)
        window.closeNewChat()
        window.openNewChat(local = true, projectKey = null)
        assertEquals("Local draft", window.newChat?.text)
    }

    private val session = ChatFileSlot(ChatFileOwner(true, null, "phone"), "session")
    private fun downloadTarget() = ChatFileSaveTarget(ChatFileTicket(session, 4), null, 1u,
        ChatFileDownload("item", 0u, MobileChatFile("archive.zip", "application/zip", 3uL, "checksum", "file-id")))

    @Test fun restoredPickerUsesItsLaunchIdAndTheCurrentOwnerAndGeneration() = runBlocking {
        val requests = ChatFileRequests(this)
        val original = requests.beginPick(session, 4)
        val restoredId = original.id
        assertTrue(requests.takePick(restoredId, session, 4))
        assertFalse(requests.takePick(restoredId, session, 4))
        val old = requests.beginPick(session, 4)
        val newer = requests.beginPick(session, 5)
        assertFalse(requests.takePick(old.id, session, 5))
        assertFalse(requests.takePick(newer.id, session, 6))
        val local = requests.beginPick(session, 5)
        assertFalse(requests.takePick(local.id, session.copy(owner = ChatFileOwner(false, null, "phone")), 5))
    }

    @Test fun failedPrivateDownloadCannotLaunchTheDocumentCreator() = runBlocking {
        val requests = ChatFileRequests(this)
        val target = downloadTarget()
        val temp = File.createTempFile("chat-partial", ".bin")
        var failed = false
        requireNotNull(requests.prepare(target, { temp }, download = {
            it.writeBytes(byteArrayOf(1))
            error("interrupted")
        }, current = { true }, failure = { failed = true })).join()
        assertTrue(failed)
        assertFalse(requests.choose(target))
        assertFalse(temp.exists())
        assertNull(requests.save)
    }

    @Test fun verifiedExportSurvivesNewChooserCallbackAndIsConsumedOnce() = runBlocking {
        val requests = ChatFileRequests(this)
        val target = downloadTarget()
        val bytes = byteArrayOf(0, -1, 7)
        val temp = File.createTempFile("chat-verified", ".bin")
        requireNotNull(requests.prepare(target, { temp }, { it.writeBytes(bytes) },
            current = { true }, failure = { error("download failed") })).join()
        assertTrue(requests.choose(target))
        assertFalse(requests.choose(target))
        val restored = requireNotNull(requests.save).target
        assertEquals(target.ticket.id, restored.ticket.id)
        var output: ByteArray? = null
        requireNotNull(requests.write(restored, { true }, { output = it.readBytes() }, { assertTrue(it) })).join()
        assertArrayEquals(bytes, output)
        assertFalse(temp.exists())
        assertNull(requests.write(restored, { true }, { error("duplicate") }, {}))
    }

    @Test fun lostAuthorityAfterDestinationSelectionPreservesAnExistingDocument() = runBlocking {
        val requests = ChatFileRequests(this)
        val target = downloadTarget()
        val temp = File.createTempFile("chat-verified", ".bin")
        val destination = File.createTempFile("chat-existing", ".bin")
        try {
            destination.writeText("keep")
            requireNotNull(requests.prepare(target, { temp }, { it.writeBytes(byteArrayOf(1, 2, 3)) },
                current = { true }, failure = { error("download failed") })).join()
            assertTrue(requests.choose(target))
            assertNull(requests.write(target, { false }, { it.copyTo(destination, overwrite = true) }, {}))
            assertEquals("keep", destination.readText())
            assertFalse(temp.exists())
        } finally { assertTrue(Files.deleteIfExists(destination.toPath())) }
    }

    @Test fun missingPrivateCopyDoesNotCountAsCleanupFailure() {
        var failures = 0
        val cleanup = TransferFileCleanup { failures++ }
        val privateCopy = File.createTempFile("chat-cleanup", ".part")
        cleanup.discard(privateCopy)
        cleanup.discard(privateCopy)
        assertFalse(privateCopy.exists())
        assertTrue(cleanup.retry())
        assertEquals(0, failures)
    }

    @Test fun cleanupFailureKeepsTheOwnedPathPendingUntilItCanBeRemoved() {
        var failures = 0
        val cleanup = TransferFileCleanup { failures++ }
        val blockedPath = Files.createTempDirectory("chat-cleanup").toFile()
        val child = File(blockedPath, "unexpected-child")
        try {
            child.writeText("keep")
            cleanup.discard(blockedPath)
            assertEquals(1, failures)
            assertFalse(cleanup.retry())
            assertEquals("keep", child.readText())
            Files.delete(child.toPath())
            assertTrue(cleanup.retry())
            assertFalse(blockedPath.exists())
        } finally {
            if (child.exists()) Files.delete(child.toPath())
            if (blockedPath.exists()) Files.delete(blockedPath.toPath())
        }
    }

    @Test fun providerDisplayNamesStayWithinASingleDocumentName() {
        assertEquals("Anhang.pdf", safeChatFileName("../remote\\Anhang.pdf"))
        assertEquals("Datei", safeChatFileName(".../.."))
        assertEquals("Daten.zip", safeChatFileName("Da\nten.zip"))
    }
}
