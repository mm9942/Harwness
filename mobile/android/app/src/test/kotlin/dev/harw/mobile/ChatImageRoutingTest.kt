package dev.harw.mobile

import androidx.lifecycle.SavedStateHandle
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.CloudCatalog
import uniffi.harw_mobile_ffi.CloudModel
import uniffi.harw_mobile_ffi.MobileImageInput
import uniffi.harw_mobile_ffi.PromptImage
import uniffi.harw_mobile_ffi.SessionCursor
import uniffi.harw_mobile_ffi.TranscriptEntry
import uniffi.harw_mobile_ffi.TranscriptKind
import uniffi.harw_mobile_ffi.UserTranscriptPresentation

class ChatImageRoutingTest {
    private fun model(provider: String, id: String, inputs: List<String>, aliases: List<String> = emptyList()) = CloudModel(
        key = "$provider/$id", id = id, name = null, provider = provider, aliases = aliases,
        contextWindow = null, maxTokens = null, reasoning = false, inputTypes = inputs, lifecycle = "active",
    )

    private val models = listOf(
        model("acme", "vendor/seeing", listOf("text", "image"), aliases = listOf("latest")),
        model("acme", "blind", listOf("text")),
        model("acme", "plain", emptyList()),
        model("other", "elsewhere", listOf("text", "image")),
    )

    private fun manage(liveModel: String?, liveProvider: String? = "acme", session: String? = "chat") = ManageState(
        catalog = CloudCatalog(emptyList(), models, emptyList(), liveProvider, liveModel, ""),
        catalogSessionId = session,
    )

    @Test
    fun serverTargetUsesTheLiveModelOfThisSessionsCatalog() {
        fun input(model: String, provider: String = "acme") =
            serverChatImageTarget(manage(model, provider), "chat", null).input
        assertEquals(MobileImageInput.SUPPORTED, input("vendor/seeing"))
        assertEquals(MobileImageInput.SUPPORTED, input("latest"))
        assertEquals(MobileImageInput.UNSUPPORTED, input("blind"))
        assertEquals(MobileImageInput.UNKNOWN, input("plain"))
        assertEquals(MobileImageInput.UNKNOWN, input("elsewhere"))
        assertEquals("acme/blind", serverChatImageTarget(manage("blind"), "chat", "saved").label)
        assertEquals(MobileImageInput.UNKNOWN, serverChatImageTarget(manage("blind", null), "chat", null).input)
    }

    @Test
    fun serverTargetIgnoresTheCatalogOfAnotherSession() {
        val target = serverChatImageTarget(manage("blind", session = "other-chat"), "chat", "saved")
        assertEquals(ChatImageTarget("saved", MobileImageInput.UNKNOWN), target)
        assertNull(chatImageLine(target))
        val unnamed = serverChatImageTarget(ManageState(), "chat", null)
        assertEquals(R.string.chat_image_send_to_chat_model, chatImageLine(unnamed))
    }

    @Test
    fun newServerChatUsesThePickAndSplitsItOnlyOnce() {
        val defaults = manage("blind", session = null)
        assertEquals(
            ChatImageTarget("acme/vendor/seeing", MobileImageInput.SUPPORTED),
            newServerChatImageTarget(defaults, "acme/vendor/seeing"),
        )
        assertTrue(newServerChatImageTarget(defaults, "acme/blind").refusesImages)
        assertEquals(ChatImageTarget("acme/blind", MobileImageInput.UNKNOWN), newServerChatImageTarget(defaults, null))
        assertEquals(MobileImageInput.UNKNOWN, newServerChatImageTarget(manage("blind"), "acme/blind").input)
        assertEquals(MobileImageInput.UNKNOWN, newServerChatImageTarget(defaults, "blind").input)
    }

    @Test
    fun phoneTargetsNameTheModelAndOnlyABlindDeviceModelCannotBeForced() {
        val seeing = ChatImageTarget("mine/seeing", MobileImageInput.SUPPORTED)
        assertEquals(R.string.chat_image_send_to, chatImageLine(seeing))
        val blind = ChatImageTarget("mine/blind", MobileImageInput.UNSUPPORTED)
        assertEquals(R.string.chat_image_send_unsupported, chatImageLine(blind))
        assertTrue(blind.refusesImages && blind.canSendAnyway)
        val unknown = ChatImageTarget("mine/plain", MobileImageInput.UNKNOWN)
        assertNull(chatImageLine(unknown))
        assertFalse(unknown.refusesImages)

        val direct = ggufImageTarget("phone", seesImages = true, direct = true)
        assertEquals(R.string.chat_image_send_to, chatImageLine(direct))
        assertTrue(direct.canSendAnyway)
        val described = ggufImageTarget("phone", seesImages = true, direct = false)
        assertEquals(R.string.chat_image_send_described, chatImageLine(described))
        assertFalse(described.refusesImages)
        for (mode in listOf(true, false)) {
            val noProjector = ggufImageTarget("phone", seesImages = false, direct = mode)
            assertEquals(R.string.chat_image_send_unsupported, chatImageLine(noProjector))
            assertTrue(noProjector.refusesImages)
            assertFalse(noProjector.canSendAnyway)
        }
    }

    private val local = ChatFileSlot(ChatFileOwner(true, null, "phone"), "chat")
    private val cloud = ChatFileSlot(ChatFileOwner(false, null, "phone", SessionProfileVisit("first", 1L)), "chat")

    private fun image(name: String, data: String = "YQ==") = DraftImage(name, PromptImage("image/jpeg", data), 1)

    @Test
    fun moreThanFiftyImagesStayInTheDraftInOrder() {
        val window = HarwWindowModel(SavedStateHandle())
        val names = (1..60).map { "image-$it" }
        assertEquals(DraftImageAdd.Refused, window.newChatAttach(image("early")))
        window.openNewChat(local = true, projectKey = null)
        for (name in names) {
            assertEquals(DraftImageAdd.Added, window.attachImage(local, image(name)))
            assertEquals(DraftImageAdd.Added, window.newChatAttach(image(name)))
        }
        assertEquals(names, window.draft(local).images.map { it.label })
        assertEquals(names, window.newChat?.images?.map { it.label })
    }

    @Test
    fun memoryGuardCountsTheEncodedTextIncludingTheNextImage() {
        val held = listOf(image("a", "x".repeat(40)), image("b", "x".repeat(40)))
        assertTrue(fitsPromptImages(held, image("c", "x".repeat(20)), budget = 100))
        assertFalse(fitsPromptImages(held, image("c", "x".repeat(21)), budget = 100))
        assertEquals(25L, promptImageBudget(100))
    }

    private val before = SessionCursor(3u, 10uL, 0u)
    private val after = SessionCursor(3u, 12uL, 0u)

    private fun sent(
        text: String = "Look", draftText: String = text, previous: String? = "old-user", data: String = "YQ==",
    ) = SentImageMessage(text, draftText, listOf(image("sent", data)), 1, "request", before, previous)

    private fun user(id: String, text: String = "Look", images: UInt = 1u) =
        TranscriptEntry(id, TranscriptKind.USER, text, null, emptyList(), UserTranscriptPresentation(text, images))

    private fun row(id: String, kind: TranscriptKind, text: String) =
        TranscriptEntry(id, kind, text, null, emptyList(), null)

    private val notice = row("notice", TranscriptKind.ERROR, RejectedImagesNotice)
    private val old = user("old-user", "Earlier", 0u)

    @Test
    fun onlyTheExactNoticeBehindTheNewPromptProvesARefusal() {
        fun outcome(vararg rows: TranscriptEntry, head: SessionCursor? = after, message: SentImageMessage = sent()) =
            sentImageOutcome(message, rows.toList(), head)
        val prompt = user("new-user")
        val answer = row("answer", TranscriptKind.ASSISTANT, "Done")
        val timeout = row("timeout", TranscriptKind.ERROR, "The model request timed out.")

        assertEquals(SentImageOutcome.Rejected, outcome(old, prompt, notice))
        assertEquals(SentImageOutcome.Rejected, outcome(prompt, notice, message = sent(previous = null)))
        assertEquals(SentImageOutcome.Answered, outcome(old, prompt, answer))
        assertEquals(SentImageOutcome.Answered, outcome(old, prompt, notice, answer))
        assertEquals(SentImageOutcome.Waiting, outcome(old, prompt))
        assertEquals(SentImageOutcome.Waiting, outcome(old, prompt, timeout))
        val olderImages = notice.copy(text = AnsweredImagesNotice)
        assertEquals(SentImageOutcome.Waiting, outcome(old, prompt, olderImages))
        assertEquals(SentImageOutcome.Answered, outcome(old, prompt, olderImages, answer))
        assertEquals(SentImageOutcome.Rejected, outcome(old, prompt, olderImages, notice))
        assertEquals(SentImageOutcome.Waiting, outcome(old, prompt, notice.copy(text = "Quoted: $RejectedImagesNotice")))
        // An older refusal of the same words says nothing about this message.
        assertEquals(SentImageOutcome.Waiting, outcome(user("older"), notice, old, prompt))
        assertEquals(SentImageOutcome.Waiting, outcome(old, prompt, user("later", "Next", 0u), notice))
        assertEquals(SentImageOutcome.Waiting, outcome(prompt, notice))
        assertEquals(SentImageOutcome.Waiting, outcome(old, user("mobile-request"), notice))
        assertEquals(SentImageOutcome.Waiting, outcome(old, user("twin"), prompt, notice))
        assertEquals(SentImageOutcome.Waiting, outcome(old, user("new-user", images = 2u), notice))
        assertEquals(SentImageOutcome.Waiting, outcome(old, prompt, notice, head = before))
        assertEquals(SentImageOutcome.Waiting, outcome(old, prompt, notice, head = null))
    }

    @Test
    fun refusedMessageReturnsAsAnOrdinaryUnsentDraft() {
        val window = HarwWindowModel(SavedStateHandle())
        val message = sent(text = "(Bild)", draftText = "")
        window.sentImages.remember(local, message)
        assertTrue(window.restoreSentImages(local, message, "Image too large", asked = false))
        assertEquals(SessionDraft("", images = message.images, error = "Image too large"), window.draft(local))
        assertNull(window.draft(local).attempt)
        assertNull(window.sentImages[local])
        assertFalse(window.restoreSentImages(local, message, null, asked = true))
    }

    @Test
    fun typedDraftIsKeptUntilTheUserAsksAndThenMerged() {
        val window = HarwWindowModel(SavedStateHandle())
        val message = sent()
        window.sentImages.remember(local, message)
        window.edit(local, "New words")
        window.attachImage(local, image("new"))
        assertFalse(window.restoreSentImages(local, message, null, asked = false))
        assertEquals("New words", window.draft(local).text)
        assertSame(message, window.sentImages[local])
        assertTrue(window.restoreSentImages(local, message, null, asked = true))
        assertEquals("Look\n\nNew words", window.draft(local).text)
        assertEquals(listOf("sent", "new"), window.draft(local).images.map { it.label })
        assertNull(window.draft(local).attempt)
    }

    @Test
    fun draftsInDeliveryAndDraftsWithFilesAreNotReplaced() {
        val attempt = DraftAttempt("Look", before, "other-request")
        for (asked in listOf(true, false)) {
            assertNull(returnSentMessage(SessionDraft(sending = true), false, sent(), null, asked))
            assertNull(returnSentMessage(SessionDraft(uncertain = true), false, sent(), null, asked))
            assertNull(returnSentMessage(SessionDraft(attempt = attempt), false, sent(), null, asked))
        }
        assertNull(returnSentMessage(SessionDraft(), hasFiles = true, sent(), null, asked = false))
        assertEquals("Look", returnSentMessage(SessionDraft(), hasFiles = true, sent(), null, asked = true)?.text)
    }

    @Test
    fun aQueuedFirstMessageBlocksRestoring() {
        val window = HarwWindowModel(SavedStateHandle())
        val message = sent()
        window.sentImages.remember(local, message)
        window.queueFirstMessage(local, "First", emptyList())
        assertFalse(window.restoreSentImages(local, message, null, asked = true))
        assertSame(message, window.sentImages[local])
    }

    @Test
    fun sessionResetAndProfileChangeDropOnlyCloudMessages() {
        val changes = listOf<(HarwWindowModel) -> Unit>(
            { it.observeSessionReset(2L) },
            { it.useProfile("second") },
        )
        for (change in changes) {
            val window = HarwWindowModel(SavedStateHandle())
            window.useProfile("first")
            window.sentImages.remember(local, sent())
            window.sentImages.remember(cloud, sent())
            change(window)
            assertNotNull(window.sentImages[local])
            assertNull(window.sentImages[cloud])
        }
    }

    @Test
    fun rememberedMessagesStayWithinTheBudgetAndTheNewestAlwaysStays() {
        val kept = SentImageMessages(budget = 100)
        val other = local.copy(id = "other")
        val third = local.copy(id = "third")
        kept.remember(local, sent(data = "x".repeat(50)))
        kept.remember(other, sent(data = "x".repeat(50)))
        assertNotNull(kept[local])
        // Sending again in the first chat makes the second one the oldest.
        kept.remember(local, sent(data = "x".repeat(50)))
        kept.remember(third, sent(data = "x".repeat(50)))
        assertNull(kept[other])
        assertNotNull(kept[local])
        kept.remember(other, sent(data = "x".repeat(500)))
        assertNull(kept[local])
        assertNull(kept[third])
        assertNotNull(kept[other])
    }

    @Test
    fun allImagesOfALongMessageCanBeShownStepByStep() {
        assertEquals(50 to 0, visibleMediaPreviews(60, 0, MediaPreviewStep))
        assertEquals(60 to 0, visibleMediaPreviews(60, 0, 2 * MediaPreviewStep))
        assertEquals(40 to 10, visibleMediaPreviews(40, 80, MediaPreviewStep))
        assertEquals(40 to 60, visibleMediaPreviews(40, 80, 2 * MediaPreviewStep))
        assertEquals(40 to 80, visibleMediaPreviews(40, 80, 3 * MediaPreviewStep))
        assertEquals(0 to 0, visibleMediaPreviews(-1, -1, MediaPreviewStep))
    }
}
