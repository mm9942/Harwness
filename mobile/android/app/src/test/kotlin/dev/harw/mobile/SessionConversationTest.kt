package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileHolder
import uniffi.harw_mobile_ffi.ManageSupport
import uniffi.harw_mobile_ffi.MobileHolderKind
import uniffi.harw_mobile_ffi.MobileSessionState
import uniffi.harw_mobile_ffi.TranscriptEntry
import uniffi.harw_mobile_ffi.TranscriptKind

class SessionConversationTest {
    private fun holder(kind: MobileHolderKind) = MobileHolder(kind = kind, since = "2026-11-22T10:00:00Z")

    private fun access(
        active: Boolean = true,
        canSubmit: Boolean = true,
        holder: MobileHolder? = null,
        turnRunning: Boolean = false,
    ) = conversationAccess(active, canSubmit, holder, turnRunning)

    @Test
    fun asyncReplyStatusNeverInventsThinkingOrStreaming() {
        assertNull(chatReplyStatus(attached = true, running = false, hasReplyText = false, reloading = false, approval = false))
        assertEquals(R.string.live_chat_generating, chatReplyStatus(true, true, false, false, false))
        assertEquals(R.string.live_chat_streaming, chatReplyStatus(true, true, true, false, false))
        assertEquals(R.string.live_chat_pending, chatReplyStatus(true, true, false, false, true))
        assertEquals(R.string.live_chat_sync, chatReplyStatus(false, true, true, false, false))
        assertEquals(R.string.live_chat_reloading, chatReplyStatus(false, false, false, true, false))
    }

    @Test
    fun failedLocalReplyOverridesAnOlderRunningSummaryUntilAnotherTurnStarts() {
        val sent = TranscriptEntry("prompt", TranscriptKind.USER, "Hello", null, emptyList(), null)
        val failed = TranscriptEntry("error", TranscriptKind.ERROR, "Model unavailable", null, emptyList(), null)
        val next = sent.copy(id = "next")
        assertEquals(failed, latestReplyError(listOf(sent, failed)))
        assertNull(latestReplyError(listOf(sent, failed, next)))
        assertFalse(conversationReplyRunning(null, MobileSessionState.RUNNING, failedLocally = true))
        assertTrue(conversationReplyRunning("new-turn", MobileSessionState.RUNNING, failedLocally = true))
        assertTrue(conversationReplyRunning(null, MobileSessionState.RUNNING, failedLocally = false))
    }

    @Test
    fun localModelFailureIsAvailableWhenReopeningTheChatAfterAMinute() {
        var now = 0L
        val ledger = ChatNoticeLedger { now }
        val failure = "local-turn-1"
        assertNull(ledger.show(failure, persistent = true))
        ledger.show("transient")
        now = 120_000L
        assertFalse(ledger.isDismissed(failure))
        assertTrue(ledger.isDismissed("transient"))
        assertNull(ledger.show(failure, persistent = true))
        ledger.dismiss(failure)
        assertTrue(ledger.isDismissed(failure))
        assertFalse(ledger.isDismissed("local-turn-2"))
    }

    @Test
    fun failedReplyCanOpenTheScopedModelPickerOnlyWhileItIsAvailable() {
        val pickers = ChatQuickPickers()
        var modelOpened = 0
        var agentOpened = 0
        pickers.publish(ChatQuickChoice(enabled = true), ChatQuickChoice(enabled = true),
            onAgent = { agentOpened++ }, onModel = { modelOpened++ })
        pickers.openModel()
        pickers.publish(ChatQuickChoice(), ChatQuickChoice(),
            onAgent = { agentOpened++ }, onModel = { modelOpened++ })
        pickers.openModel()
        assertEquals(1, modelOpened)
        assertEquals(0, agentOpened)
    }

    @Test
    fun incompleteMarkerRecognizesOnlySpecificFailure() {
        assertTrue(isIncompleteResponseNotice("Antwort unvollständig: Das Ausgabe- oder Kontextlimit wurde erreicht."))
        assertTrue(isIncompleteResponseNotice("model output was truncated"))
        assertFalse(isIncompleteResponseNotice("Die Verbindung wurde beendet."))
    }

    @Test
    fun partialReplyKeepsItsLabelAfterAnotherQuestionWithoutShowingOldErrors() {
        val user = TranscriptEntry("q", TranscriptKind.USER, "Question", null, emptyList(), null)
        val partial = user.copy(id = "a", kind = TranscriptKind.ASSISTANT, text = "Partial answer")
        val stop = user.copy(id = "e", kind = TranscriptKind.ERROR, text = "Antwort unvollständig: details")
        val next = user.copy(id = "q2")
        val complete = partial.copy(id = "a2", text = "Complete answer")
        val history = listOf(user, partial, stop, next, complete)
        assertNull(latestReplyError(history))
        assertEquals(R.string.chat_reply_incomplete, incompleteReplyLabel(history, 1))
        assertNull(incompleteReplyLabel(history, 4))
        assertNull(incompleteReplyLabel(listOf(user, stop), 0))
        assertNull(incompleteReplyLabel(listOf(partial, stop.copy(kind = TranscriptKind.USER)), 0))
        assertNull(incompleteReplyLabel(listOf(partial, stop.copy(text = "Connection lost")), 0))
        assertNull(incompleteReplyLabel(listOf(partial, next, stop), 0))
    }

    @Test
    fun livePreviewWindowUsesUtf8BytesIncludingSnapshotBoundaryRounding() {
        val cap = 1024 * 1024
        assertNull(liveReplyPreviewLabel("Ordinary answer"))
        assertNull(liveReplyPreviewLabel("x".repeat(cap - 4)))
        assertNull(liveReplyPreviewLabel("🧭".repeat(cap / 4 - 1)))
        assertEquals(R.string.chat_reply_live_window, liveReplyPreviewLabel("x".repeat(cap)))
        assertEquals(R.string.chat_reply_live_window, liveReplyPreviewLabel("🧭".repeat(cap / 4)))
        assertEquals(R.string.chat_reply_live_window, liveReplyPreviewLabel("界".repeat((cap - 4) / 3) + "a"))
    }

    @Test
    fun originalHistoricalIdsRemainSelectableThroughTheLaterRows() {
        fun user(id: String, text: String = id) = TranscriptEntry(id, TranscriptKind.USER, text, null, emptyList(), null)
        val current = listOf(user("prefix"), user("replacement"), user("current-later"))
        val archived = listOf(user("old-id", "Old prompt"), user("old-later"))
        val ui = VersionsUi(
            versions = mapOf("prefix" to listOf(ChatVersion(archived))),
            viewing = mapOf("prefix" to 0),
            onView = { _, _ -> },
            onEdit = { _, _, _ -> },
        )
        val (shown, firstArchived) = applyViewing(current, ui)
        assertEquals("old-id", shown[1].id)
        assertEquals("Old prompt", shown[1].text)
        assertEquals("prefix", selectedForkRow(shown, 0, firstArchived)?.selected?.itemId)
        assertEquals("old-id", selectedForkRow(shown, 1, firstArchived)?.selected?.itemId)
        assertEquals("old-later", selectedForkRow(shown, 2, firstArchived)?.selected?.itemId)
        assertEquals("current-later", selectedForkRow(current, 2, Int.MAX_VALUE)?.selected?.itemId)
    }

    @Test
    fun freeSessionIsWritable() {
        assertEquals(ConversationAccess.Writable, access())
        assertNull(holderBannerText(ConversationAccess.Writable, null))
        assertNull(holderBadge(null))
    }

    @Test
    fun offlineBeatsEverything() {
        assertEquals(ConversationAccess.Offline, access(active = false, holder = holder(MobileHolderKind.TUI)))
    }

    @Test
    fun terminalJobAndUnknownHoldersBlockSending() {
        for (kind in listOf(MobileHolderKind.TUI, MobileHolderKind.JOB, MobileHolderKind.UNKNOWN)) {
            val result = access(holder = holder(kind))
            assertEquals(ConversationAccess.HeldElsewhere, result)
            assertNotNull(holderBannerText(result, holder(kind)))
            assertNotNull(holderBadge(holder(kind)))
        }
        assertEquals(R.string.live_chat_terminal_lock, holderBannerText(ConversationAccess.HeldElsewhere, holder(MobileHolderKind.TUI)))
    }

    @Test
    fun gatewayHolderOnlyBlocksWhenNoOwnTurnRuns() {
        val gateway = holder(MobileHolderKind.GATEWAY)
        assertEquals(ConversationAccess.RunningOnGateway, access(holder = gateway, turnRunning = false))
        assertEquals(ConversationAccess.Writable, access(holder = gateway, turnRunning = true))
        assertEquals(R.string.live_chat_on_gateway, holderBadge(gateway))
    }

    @Test
    fun serverReadOnlyIsReadOnlyState() {
        val result = access(canSubmit = false)
        assertEquals(ConversationAccess.ReadOnly, result)
        assertEquals(R.string.live_chat_readonly, composerHint(result))
        assertEquals(R.string.live_chat_compose, composerHint(ConversationAccess.Writable))
    }

    @Test
    fun onlyAssistantTextIsMarkdown() {
        assertTrue(rendersMarkdown(TranscriptKind.ASSISTANT))
        assertFalse(rendersMarkdown(TranscriptKind.USER))
        assertFalse(rendersMarkdown(TranscriptKind.TOOL))
        assertFalse(rendersMarkdown(TranscriptKind.ERROR))
        assertFalse(rendersMarkdown(TranscriptKind.REASONING))
    }

    @Test
    fun rejectedImagesNoticeIsTranslatedUntilTheProviderMessageIsKnown() {
        assertEquals(R.string.chat_image_send_rejected, localFailureLabel(RejectedImagesNotice, null))
        assertEquals(R.string.chat_image_send_rejected, localFailureLabel(RejectedImagesNotice, ""))
        assertNull(localFailureLabel(RejectedImagesNotice, "At most 20 images are allowed"))
        assertNull(localFailureLabel("The agent wrote: $RejectedImagesNotice", null))
    }

    private fun support(
        manage: Boolean = true,
        stepup: Boolean = true,
        control: Boolean = true,
    ) = ManageSupport(
        manage = manage,
        stepup = stepup,
        observe = true,
        steer = true,
        approve = true,
        control = control,
    )

    @Test
    fun newChatNeverInheritsTheLiveModelOfAnotherSession() {
        val catalog = uniffi.harw_mobile_ffi.CloudCatalog(
            emptyList(), emptyList(), emptyList(), "personal", "vendor/model", "",
        )
        val previous = ManageState(catalog = catalog, catalogSessionId = "other-chat")
        assertNull(previous.modelCatalogFor(null))
        assertNull(previous.modelCatalogFor("current-chat"))
        assertEquals(catalog, previous.modelCatalogFor("other-chat"))
        val defaults = previous.copy(catalogSessionId = null)
        assertEquals(catalog, defaults.modelCatalogFor(null))
        assertNull(defaults.modelCatalogFor("other-chat"))
    }

    @Test
    fun modelChipLabelPrefersLive() {
        assertEquals("l", modelChipLabel("s", "l"))
        assertEquals("s", modelChipLabel("s", null))
        assertNull(modelChipLabel(null, null))
    }

    @Test
    fun modelChipBlockReasons() {
        assertEquals(R.string.live_chat_not_active, modelChipBlock(support(), active = false))
        assertEquals(R.string.live_chat_no_manage, modelChipBlock(null, active = true))
        assertEquals(R.string.live_chat_no_manage, modelChipBlock(support(manage = false), active = true))
        assertEquals(R.string.live_chat_no_control, modelChipBlock(support(control = false), active = true))
        assertNull(modelChipBlock(support(control = true), active = true))
    }

    @Test
    fun slashOpensCommandsOnlyForBareSlash() {
        assertTrue(slashOpensCommands("/", true))
        assertFalse(slashOpensCommands("/m", true))
        assertFalse(slashOpensCommands("", true))
        assertFalse(slashOpensCommands("/", false))
    }

    @Test
    fun switchableModelsDropRetired() {
        val result = switchableModels(listOf("a" to "active", "b" to "retired")) { it.second }
        assertEquals(listOf("a" to "active"), result)
    }
}
