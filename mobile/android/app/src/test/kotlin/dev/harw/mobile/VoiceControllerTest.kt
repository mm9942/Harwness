package dev.harw.mobile

import androidx.compose.ui.text.TextRange
import androidx.compose.ui.text.input.TextFieldValue
import org.junit.Assert.*
import org.junit.Test

class VoiceControllerTest {
    private class Fake : VoiceOwner {
        var permitted = true
        var clip = true
        var accepts = true
        var opens = 0
        var sent = 0
        var requests = 0
        var releases = 0
        var edits = mutableListOf<TextFieldValue>()
        lateinit var emit: (VoiceSignal) -> Unit
        override fun current() = permitted
        override fun open(draft: TextFieldValue, report: (VoiceSignal) -> Unit): VoiceTake {
            opens++
            emit = report
            return object : VoiceTake {
                override fun current() = permitted
                override fun allowsDirectSend() = clip
                override fun start() = report(VoiceSignal.Started)
                override fun transcribe() { requests++ }
                override fun sendTranscript() { sent++; report(VoiceSignal.Dispatch) }
                override fun applyDraft(candidate: TextFieldValue): Boolean {
                    if (accepts) edits += candidate
                    return accepts
                }
                override fun close() { releases++ }
            }
        }
    }

    private val fake = Fake()
    private var foreground = true
    private val controller = VoiceController(fake, { foreground }) {}
    private val draft = TextFieldValue("A old B", TextRange(5, 2))

    private fun start(field: TextFieldValue = draft) {
        controller.begin(field)
        fake.emit(VoiceSignal.Meter(100, 0.6f))
    }

    @Test fun stopOnlyInsertsOnceAtTheSelection() {
        start()
        controller.transcribe()
        controller.transcribe()
        controller.sendTranscript()
        fake.emit(VoiceSignal.Progress(42))
        fake.emit(VoiceSignal.Progress(39))
        assertEquals(42, controller.view.percent)
        fake.emit(VoiceSignal.Final("new"))
        fake.emit(VoiceSignal.Final("late"))
        assertEquals(TextFieldValue("A new B", TextRange(5)), fake.edits.single())
        assertEquals(1, fake.requests)
        assertEquals(1, fake.releases)
        assertEquals(0, fake.sent)
    }

    @Test fun onlyExplicitAuthorizedSendCanDeliver() {
        start(TextFieldValue())
        controller.sendTranscript()
        controller.sendTranscript()
        controller.transcribe()
        fake.emit(VoiceSignal.Final("unexpected"))
        fake.emit(VoiceSignal.Delivered)
        assertEquals(1, fake.sent)
        assertEquals(0, fake.requests)
        assertTrue(fake.edits.isEmpty())
        assertEquals(VoiceNotice.SENT, controller.view.notice)
    }

    @Test fun recheckDirectCapabilityAtTap() {
        start(TextFieldValue())
        fake.clip = false
        controller.sendTranscript()
        assertEquals(0, fake.sent)
        assertEquals(1, fake.releases)
    }

    @Test fun cannotReuseAnOldCallbackInAnotherTake() {
        start()
        controller.transcribe()
        val late = fake.emit
        controller.cancel()
        controller.cancel()
        start()
        controller.transcribe()
        late(VoiceSignal.Final("from previous visit"))
        assertTrue(fake.edits.isEmpty())
        fake.emit(VoiceSignal.Final("ok"))
        assertEquals("A ok B", fake.edits.single().text)
        assertEquals(2, fake.releases)
    }

    @Test fun pauseConvertsOneSegmentToEditableText() {
        start()
        controller.transcribe(pauseAfter = true)
        fake.emit(VoiceSignal.Meter(500, 1f))
        assertEquals(100L, controller.view.capturedMs)
        fake.emit(VoiceSignal.Final("section"))
        assertEquals("A section B", fake.edits.single().text)
        assertEquals(VoiceNotice.CONTINUE, controller.view.notice)
        assertEquals(1, fake.releases)
        assertEquals(0, fake.sent)
    }

    @Test fun limitCanOnlyDowngradeToEdit() {
        start()
        repeat(80) { fake.emit(VoiceSignal.Meter(200L + it, 1.5f)) }
        fake.emit(VoiceSignal.Meter(500L, Float.NaN))
        assertEquals(List(64) { 1f }, controller.view.peaks)
        assertEquals(279L, controller.view.capturedMs)
        fake.emit(VoiceSignal.EditOnly)
        controller.sendTranscript()
        assertFalse(controller.view.canFinish)
        assertEquals(0, fake.requests + fake.sent)
        assertEquals(SpeechIntent.EDIT, speechIntent(true, ForegroundSpeechCapture.End.EDIT))
        assertNull(speechIntent(false, ForegroundSpeechCapture.End.SEND))
        assertNull(speechIntent(true, ForegroundSpeechCapture.End.CANCEL))
        assertNull(speechIntent(true, ForegroundSpeechCapture.End.FAILED))
    }

    @Test fun partialIsOnlyAPreviewAndClearedOnCancel() {
        start()
        controller.transcribe()
        fake.emit(VoiceSignal.Preview("partial"))
        assertEquals("partial", controller.view.preview)
        assertFalse(controller.view.toString().contains("partial"))
        controller.cancel()
        assertNull(controller.view.preview)
        assertTrue(fake.edits.isEmpty())
    }

    @Test fun nonemptyDraftAndCommandsNeverQualifyForDirectSend() {
        start()
        controller.sendTranscript()
        assertEquals(0, fake.sent)
        assertFalse(canDirectSpeech("  /setup hello", true, true))
        assertFalse(canDirectSpeech("ordinary text", false, true))
        assertFalse(canDirectSpeech("ordinary text", true, false))
        assertTrue(canDirectSpeech("ordinary text", true, true))
        assertFalse(validVoiceText("x".repeat(16_385)))
        assertFalse(validVoiceText("é".repeat(8_193)))
        assertFalse(validVoiceText("a\u0000b"))
        assertNull(insertSpeech(TextFieldValue("😀", TextRange(1)), "word"))
    }

    @Test fun staleVisitAndBackgroundNeverApply() {
        start()
        controller.transcribe()
        fake.permitted = false
        fake.emit(VoiceSignal.Final("wrong visit"))
        fake.permitted = true
        start(TextFieldValue())
        foreground = false
        controller.sendTranscript()
        controller.begin(draft)
        assertEquals(2, fake.opens)
        assertEquals(2, fake.releases)
        assertEquals(0, fake.sent)
        assertTrue(fake.edits.isEmpty())
    }

    @Test fun validationRejectsTheWholeResult() {
        start()
        fake.accepts = false
        controller.transcribe()
        fake.emit(VoiceSignal.Final("too long"))
        assertEquals(VoiceNotice.INVALID, controller.view.notice)
        assertTrue(fake.edits.isEmpty())
        assertNull(insertSpeech(draft, "  "))
        assertNull(insertSpeech(draft.copy(composition = TextRange(0, 1)), "abc"))
    }

    @Test fun duplicateCancellationPreservesUncertainDelivery() {
        start(TextFieldValue())
        controller.sendTranscript()
        controller.cancel()
        controller.cancel()
        fake.emit(VoiceSignal.Delivered)
        assertEquals(1, fake.releases)
        assertEquals(VoiceNotice.UNCERTAIN, controller.view.notice)
    }

    @Test fun expiryWhileEditingCannotEndNextTake() {
        start()
        controller.transcribe(pauseAfter = true)
        val old = fake.emit
        old(VoiceSignal.Expired)
        assertEquals(VoiceNotice.EXPIRED, controller.view.notice)
        assertEquals(1, fake.releases)
        start()
        old(VoiceSignal.Expired)
        assertEquals(VoicePhase.LIVE, controller.view.phase)
        controller.cancel()
    }

    @Test fun expiryAfterExplicitSendRequiresReconciliation() {
        start(TextFieldValue())
        controller.sendTranscript()
        fake.permitted = false
        fake.emit(VoiceSignal.Expired)
        fake.emit(VoiceSignal.Delivered)
        assertEquals(VoiceNotice.UNCERTAIN, controller.view.notice)
        assertEquals(1, fake.sent)
        assertTrue(fake.edits.isEmpty())
    }

    @Test fun revocationWhileIdleBetweenSamplesClosesWithoutWaitingForSamples() {
        start()
        fake.permitted = false
        controller.revalidate()
        assertFalse(controller.view.active)
        assertEquals(1, fake.releases)
        assertEquals(0, fake.sent + fake.requests)
    }

    @Test fun silenceAtTheCaptureLimitLeavesTheDraftAlone() {
        start()
        fake.emit(VoiceSignal.Silent)
        assertEquals(VoiceNotice.SILENT, controller.view.notice)
        assertEquals(0, fake.sent + fake.requests)
        assertTrue(fake.edits.isEmpty())
    }

    @Test fun localHandoffSurvivesPermitConsumptionWithoutClaimingDelivery() {
        start(TextFieldValue())
        controller.sendTranscript()
        fake.permitted = false
        fake.emit(VoiceSignal.PersonalDone(SpeechDelivery.DISPATCHED))
        fake.emit(VoiceSignal.Delivered)
        assertEquals(VoiceNotice.HANDED_OFF, controller.view.notice)
        assertEquals(1, fake.releases)
        assertTrue(fake.edits.isEmpty())
    }

    @Test fun uncertainSendDoesNotRetryOrInsert() {
        start(TextFieldValue())
        controller.sendTranscript()
        fake.emit(VoiceSignal.Uncertain)
        fake.emit(VoiceSignal.Delivered)
        assertEquals(1, fake.sent)
        assertTrue(fake.edits.isEmpty())
        assertEquals(VoiceNotice.UNCERTAIN, controller.view.notice)
    }
}
