package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileChatFile
import uniffi.harw_mobile_ffi.TranscriptEntry
import uniffi.harw_mobile_ffi.TranscriptKind

class ChatTranscriptExportTest {
    @Test
    fun leadingSlashRoutesOnlyKnownCommandsLocally() {
        assertEquals(ChatSlashCommand.Export, parseChatSlashCommand(" /ExPoRt "))
        assertEquals(ChatSlashCommand.Export, parseChatSlashCommand("/transcript"))
        assertEquals(ChatSlashCommand.Help, parseChatSlashCommand("/"))
        assertEquals(ChatSlashCommand.Help, parseChatSlashCommand("/help"))
        assertEquals(ChatSlashCommand.Unknown, parseChatSlashCommand("/export to an external site"))
        assertEquals(ChatSlashCommand.Unknown, parseChatSlashCommand("/unknown"))
        assertNull(parseChatSlashCommand("Show an example of /export"))
    }

    @Test
    fun composerRouterNeverInvokesModelSendForAnyLeadingSlash() {
        var sent = 0
        val commands = mutableListOf<ChatSlashCommand>()
        for (text in listOf("/export", "/transcript", " /unknown ", "/help", "Explain /export")) {
            routeChatComposerSend(text, { sent++ }, { commands.add(it) })
        }
        assertEquals(1, sent)
        assertEquals(
            listOf(ChatSlashCommand.Export, ChatSlashCommand.Export, ChatSlashCommand.Unknown, ChatSlashCommand.Help),
            commands,
        )
    }

    @Test
    fun visibleExportExcludesReasoningToolErrorsRemainingEchoAndMediaRefs() {
        fun row(id: String, kind: TranscriptKind, text: String, images: List<String> = emptyList()) =
            TranscriptEntry(id = id, kind = kind, text = text, images = images, toolState = null, userPresentation = null)
        val rows = listOf(
            row("u", TranscriptKind.USER, "Question", listOf("opaque-private-media-ref")),
            row("n1", TranscriptKind.NOTICE, "Worker: [image]"),
            row("n2", TranscriptKind.NOTICE, "Worker: [image]"),
            row("a", TranscriptKind.ASSISTANT, "Response"),
            row("r", TranscriptKind.REASONING, "hidden"),
            row("t", TranscriptKind.TOOL, "hidden"),
            row("e", TranscriptKind.ERROR, "hidden"),
            row("mobile-new", TranscriptKind.USER, "uncommitted"),
        )
        val text = (renderChatTranscript(
            rows, "User", "Agent", "Hintergrundmeldung", { "[$it file omitted]" }, { "[$it image omitted]" },
        ) as ChatTranscriptText.Ready).text
        assertEquals(
            "User:\nQuestion\n[1 image omitted]\n\n" +
                "Hintergrundmeldung:\nWorker: [image]\n\n" +
                "Hintergrundmeldung:\nWorker: [image]\n\nAgent:\nResponse\n",
            text,
        )
        assertFalse(text.contains("opaque-private-media-ref"))
    }

    @Test
    fun fileOnlyPromptsRequireSeparateRetrievalAndNoticeReplayUsesTheItemId() {
        val file = MobileChatFile("private.txt", "text/plain", 123uL, "d".repeat(64), "private-id")
        val user = TranscriptEntry(
            id = "u", kind = TranscriptKind.USER, text = "", images = emptyList(),
            toolState = null, userPresentation = null, files = listOf(file),
        )
        val notice = user.copy(id = "one", kind = TranscriptKind.NOTICE, text = "Ready")
        val export = renderChatTranscript(
            listOf(user, notice, notice.copy(text = "repeated"), notice.copy(id = "two")),
            "User", "Agent", "Notice", { "[$it file omitted]" }, { error("unexpected images") },
        )
        assertEquals(
            "User:\n\n[1 file omitted]\n\nNotice:\nReady\n\nNotice:\nReady\n",
            (export as ChatTranscriptText.Ready).text,
        )
    }
}
