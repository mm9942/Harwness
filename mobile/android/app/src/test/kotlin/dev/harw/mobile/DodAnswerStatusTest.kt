package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileDodAnswer
import uniffi.harw_mobile_ffi.MobileDodAnswerReceipt
import uniffi.harw_mobile_ffi.MobileDodAnswerRequest
import uniffi.harw_mobile_ffi.MobileDodDisposition
import uniffi.harw_mobile_ffi.MobileDodTicket

class DodAnswerStatusTest {
    private val request = MobileDodAnswerRequest("request", MobileDodTicket("epoch", "finding", "digest", 2uL),
        MobileDodAnswer.TREAT_AS_LOW)
    private val receipt = MobileDodAnswerReceipt(request, 42, MobileDodDisposition.SKIPPED_CURRENT_TRIAGE)
    private val pending = DodAnswerStatus(loaded = true, unresolved = listOf(request), recipient = "actor-a")

    @Test
    fun confirmationShowsDistinctAnswersAndTheActualTriageEffect() {
        assertEquals(R.string.dod_answer_allow, dodAnswerLabel(MobileDodAnswer.ALLOW_CURRENT))
        assertEquals(R.string.dod_answer_low, dodAnswerLabel(MobileDodAnswer.TREAT_AS_LOW))
        assertEquals(R.string.dod_answer_normal, dodAnswerLabel(MobileDodAnswer.TREAT_NORMALLY))
        assertEquals(R.string.dod_answer_confirm_skip, dodAnswerConfirmationTitle(MobileDodAnswer.ALLOW_CURRENT))
        assertEquals(R.string.dod_answer_confirm_skip, dodAnswerConfirmationTitle(MobileDodAnswer.TREAT_AS_LOW))
        assertEquals(R.string.dod_answer_confirm_normal, dodAnswerConfirmationTitle(MobileDodAnswer.TREAT_NORMALLY))
    }

    @Test
    fun foreignOrUnverifiedActorCannotGetLookupId() {
        assertNull(pending.receiptLookup(null))
        assertNull(pending.receiptLookup("actor-b"))
        assertEquals(request.requestId, pending.receiptLookup("actor-a"))
        assertNull(pending.copy(sending = true).receiptLookup("actor-a"))
    }

    @Test
    fun onlyACompleteUnambiguousSavedRequestCanBeRechecked() {
        val other = request.copy(requestId = "second", ticket = request.ticket.copy(revision = 42uL))
        val status = pending.copy(unresolved = listOf(request, other))
        val third = request.ticket.copy(revision = 8uL)
        assertTrue(status.mayAnswer(third))
        assertFalse(status.copy(checking = other).mayAnswer(third))
        assertEquals(other, status.copy(checking = other).receiptRequest("actor-a"))
        assertEquals(other, status.receiptRequest("actor-a"))
        assertEquals(request, status.receiptRequest("actor-a", request.requestId))
        assertNull(status.receiptRequest("actor-a", "missing"))
        assertNull(status.receiptRequest("actor-b", other.requestId))
        assertNull(status.copy(sending = true).receiptRequest("actor-a"))
        assertNull(status.copy(loaded = false).receiptRequest("actor-a"))
        val duplicate = status.copy(unresolved = listOf(request, other.copy(requestId = request.requestId)))
        assertNull(duplicate.receiptRequest("actor-a", request.requestId))
    }

    @Test
    fun receiptMustMatchEntirePendingRequestAndActor() {
        val differentRevision = receipt.copy(request = request.copy(ticket = request.ticket.copy(revision = 3uL)))
        val differentChoice = receipt.copy(request = request.copy(answer = MobileDodAnswer.ALLOW_CURRENT))
        assertNull(pending.exactReceipt("actor-b", listOf(receipt)))
        assertNull(pending.exactReceipt("actor-a", listOf(differentRevision, differentChoice)))
        assertEquals(receipt, pending.exactReceipt("actor-a", listOf(differentRevision, receipt)))
    }
}
