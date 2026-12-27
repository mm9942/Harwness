package dev.harw.mobile

import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue
import org.junit.Assert.*
import org.junit.Test
import org.junit.runner.RunWith
import org.robolectric.RobolectricTestRunner

@RunWith(RobolectricTestRunner::class)
class PersonalSpeechLinkTest {
    private val permit = PersonalUiaComposerPermit()
    private val visit = Any()
    private val capture = Any()
    private val proof = object : VerifiedSpeechProof {}
    private var cursor = -1
    private var calls = 0
    private var allowed = true
    private var throwOnDispatch = false
    private val grant = object : PersonalVoiceGrant {
        override fun pin() = SpeechDraftPin(permit, visit, capture, 7L, 0, 0, true)
        override fun owns(event: SpeechEvent.Verified, original: SpeechDraftPin) =
            event.ownerProof === proof && original.matches(pin())
        override fun approveInserted(original: SpeechDraftPin, event: SpeechEvent.Verified, exactText: String) =
            allowed && event.ownerProof === proof && permit.draft == exactText && permit.voiceEditRevision == 1L
    }

    private fun open(intent: SpeechIntent): PersonalSpeechLink {
        val editor = PersonalVoiceEditor(permit, { _, position -> cursor = position }, {
            calls++
            if (throwOnDispatch) error("lost handoff")
            assertTrue(permit.consume())
        })
        val link = requireNotNull(PersonalSpeechLink.open(
            TextFieldValue(permit.draft, TextRange(0)), grant, editor,
        ) { true })
        assertTrue(link.arm(intent))
        return link
    }

    private fun result(intent: SpeechIntent) = SpeechEvent.Verified("Hallo", intent, proof)

    @Test fun editedThenRestoredTextCannotReuseTheOriginalRevision() {
        val link = open(SpeechIntent.EDIT)
        permit.draft = "different"
        permit.draft = ""
        assertEquals(SpeechDelivery.DROPPED, link.finish(result(SpeechIntent.EDIT), false))
        assertEquals("", permit.draft)
    }

    @Test fun changedSelectionOrCancellationInvalidatesTheTake() {
        val first = open(SpeechIntent.SEND)
        permit.voiceSelectionChanged()
        assertEquals(SpeechDelivery.DROPPED, first.finish(result(SpeechIntent.SEND), true))
        val next = open(SpeechIntent.SEND)
        next.close()
        assertEquals(SpeechDelivery.DROPPED, next.finish(result(SpeechIntent.SEND), true))
        assertEquals(0, calls)
    }

    @Test fun editUsesPatchCAndMovesTheCursorOnlyOnce() {
        val link = open(SpeechIntent.EDIT)
        assertEquals(SpeechDelivery.DRAFT, link.finish(result(SpeechIntent.EDIT), true))
        assertEquals(5, cursor)
        assertEquals(0, calls)
        assertEquals(SpeechDelivery.DROPPED, link.finish(result(SpeechIntent.EDIT), true))
        assertEquals("Hallo", permit.draft)
    }

    @Test fun deniedHandoffPreservesTheDraft() {
        val link = open(SpeechIntent.SEND)
        allowed = false
        assertEquals(SpeechDelivery.DRAFT, link.finish(result(SpeechIntent.SEND), true))
        assertEquals("Hallo", permit.draft)
        assertEquals(0, calls)
        assertFalse(permit.used)
    }

    @Test fun receiptFromAnotherTakeCannotEditOrSend() {
        val link = open(SpeechIntent.SEND)
        val other = SpeechEvent.Verified("Hallo", SpeechIntent.SEND, object : VerifiedSpeechProof {})
        assertEquals(SpeechDelivery.DROPPED, link.finish(other, true))
        assertTrue(permit.draft.isEmpty())
        assertEquals(0, calls)
    }

    @Test fun localDispatchIsConsumedOnlyOnce() {
        val link = open(SpeechIntent.SEND)
        assertEquals(SpeechDelivery.DISPATCHED, link.finish(result(SpeechIntent.SEND), true))
        assertEquals(SpeechDelivery.DROPPED, link.finish(result(SpeechIntent.SEND), true))
        assertEquals(1, calls)
        assertEquals(-1, cursor)
    }

    @Test fun unknownNeverRetries() {
        val link = open(SpeechIntent.SEND)
        throwOnDispatch = true
        assertEquals(SpeechDelivery.UNKNOWN, link.finish(result(SpeechIntent.SEND), true))
        assertEquals(SpeechDelivery.DROPPED, link.finish(result(SpeechIntent.SEND), true))
        assertEquals(1, calls)
    }
}
