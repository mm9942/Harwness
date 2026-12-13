package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileSessionState
import uniffi.harw_mobile_ffi.TranscriptEntry
import uniffi.harw_mobile_ffi.TranscriptKind

class LocalChatProviderRecoveryTest {
    @Test
    fun restoredLocalNoticesAreTranslatedOnlyForExactCategories() {
        val missing = "The model returned no visible answer."
        val generic = "The model request failed before a complete reply was available."
        assertEquals(R.string.chat_model_empty, localFailureLabel(missing, null))
        assertEquals(R.string.chat_model_empty, localFailureLabel(missing, "live provider diagnostic"))
        assertEquals(R.string.chat_model_credentials,
            localFailureLabel("The provider rejected the credentials for this request.", null))
        assertNull(localFailureLabel("untrusted detail $missing", null))
        assertNull(localFailureLabel(generic, "No model selected"))
        assertEquals(R.string.chat_model_failure, localFailureLabel(generic, null))
        assertNull(localFailureLabel(null, null))
    }

    @Test
    fun failedLocalReplyStaysVisibleAndChangingProviderDoesNotSendAgain() {
        val gate = SessionActionGate()
        val generation = gate.open()
        val action = SessionAction("local-session", SessionActionKind.Send)
        val firstSend = requireNotNull(gate.begin(generation, action))
        assertNull(gate.begin(generation, action))
        assertTrue(gate.finish(firstSend))

        val firstPrompt = row("prompt-1", TranscriptKind.USER, "Hello")
        val failedReply = row("failure-1", TranscriptKind.ERROR, "The configured provider refused this request")
        val failedTranscript = listOf(firstPrompt, failedReply)
        assertEquals(failedReply, latestReplyError(failedTranscript))
        assertFalse(conversationReplyRunning(null, MobileSessionState.RUNNING, failedLocally = true))

        var now = 0L
        val notices = ChatNoticeLedger { now }
        notices.show(failedReply.id, persistent = true)
        now += 90_000L
        assertFalse(notices.isDismissed(failedReply.id))

        val pickers = ChatQuickPickers()
        val trace = mutableListOf<String>()
        val modelAvailable = ChatQuickChoice(enabled = true)
        pickers.publish(ChatQuickChoice(), modelAvailable, {}, { trace += "stale picker" })
        // Refresh of the scoped controls after editing the configured provider.
        pickers.publish(ChatQuickChoice(), modelAvailable, {}, { trace += "current picker" })
        pickers.openModel()
        assertEquals(listOf("current picker"), trace)
        assertEquals(firstPrompt, failedTranscript.first())
        assertEquals(ConversationAccess.Writable, conversationAccess(true, true, null, false))

        // Picker callbacks cannot consume the next manual send's admission.
        val secondSend = requireNotNull(gate.begin(generation, action))
        assertNull(gate.begin(generation, action))
        assertTrue(gate.finish(secondSend))
        val secondPrompt = row("prompt-2", TranscriptKind.USER, "Try with the updated provider")
        assertNull(latestReplyError(failedTranscript + secondPrompt))
        assertTrue(conversationReplyRunning("second-turn", MobileSessionState.RUNNING, failedLocally = false))
    }

    @Test
    fun disabledPickerCannotInvokeThePreviouslyEnabledCallback() {
        val pickers = ChatQuickPickers()
        var opened = false
        pickers.publish(ChatQuickChoice(), ChatQuickChoice(enabled = true), {}, { opened = true })
        pickers.publish(ChatQuickChoice(), ChatQuickChoice(), {}, { opened = true })
        pickers.openModel()
        assertFalse(opened)
    }

    private fun row(id: String, kind: TranscriptKind, text: String) =
        TranscriptEntry(id, kind, text, null, emptyList(), null)
}
