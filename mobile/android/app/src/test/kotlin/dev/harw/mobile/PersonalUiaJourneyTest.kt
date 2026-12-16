package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobilePersonalUiaReceiptStatus

class PersonalUiaJourneyTest {
    @Test
    fun returningFromTheJobPickerDoesNotStartCompetingDiscoveryUntilSwitchingBack() {
        assertFalse(personalUiaDirectoryVisible(hasVisit = true, workOpen = true, hasWorkOwner = true))
        assertFalse(personalUiaDirectoryVisible(hasVisit = false, workOpen = true, hasWorkOwner = true))
        assertTrue(personalUiaDirectoryVisible(hasVisit = false, workOpen = false, hasWorkOwner = true))
        assertTrue(personalUiaDirectoryVisible(hasVisit = false, workOpen = true, hasWorkOwner = false))
        assertTrue(personalUiaDirectoryVisible(hasVisit = false, workOpen = false, hasWorkOwner = false))
    }

    @Test
    fun aSavedRowCannotSwitchAwayFromAPendingReceiptOrReopenAnActiveVisit() {
        val selected = Any()
        val other = Any()
        assertFalse(personalUiaSavedChoiceAllowed(selected, selected, true, emptySet()))
        assertTrue(personalUiaSavedChoiceAllowed(other, selected, true, emptySet()))
        assertFalse(personalUiaSavedChoiceAllowed(other, selected, true, setOf(selected)))
        assertFalse(personalUiaSavedChoiceAllowed(other, selected, false, setOf(other)))
        assertTrue(personalUiaSavedChoiceAllowed(selected, selected, false, setOf(selected)))
    }

    @Test
    fun aReverifiedChatFollowsItsNewRevisionWithoutRevivingEarlierVisits() {
        val saved = Any()
        val revised = Any()
        val priorVisit = PersonalUiaReopenSlot(saved)
        val reopening = PersonalUiaReopenSlot(saved)
        assertTrue(reopening.matches(saved))
        assertFalse(reopening.matches(revised))
        assertFalse(reopening.bind(null, revised))
        assertFalse(reopening.bind(Any(), revised))
        assertTrue(reopening.matches(saved))

        assertTrue(reopening.bind(saved, revised))
        assertTrue(reopening.matches(revised))
        assertFalse(reopening.matches(saved))
        assertFalse(priorVisit.matches(revised))
        assertFalse(reopening.bind(saved, Any()))
        assertFalse(reopening.bind(revised, Any()))
        assertTrue(reopening.matches(revised))
    }

    @Test
    fun anExactReopenKeepsItsSlotAndCannotFollowALaterReplacement() {
        val saved = Any()
        val visit = PersonalUiaReopenSlot(saved)
        assertTrue(visit.bind(saved, saved))
        assertTrue(visit.matches(saved))
        val next = Any()
        assertFalse(visit.bind(saved, next))
        assertFalse(visit.matches(next))
        assertFalse(personalUiaSelectionKeepsReceipt(saved, saved, sameReference = false, reauthorized = false))
    }

    @Test
    fun confirmedReceiptExplainsWhenNoOriginalWorkReferenceCanBeExported() {
        assertEquals(R.string.personal_uia_receipt_completed_without_export,
            personalUiaReceiptNotice(MobilePersonalUiaReceiptStatus.COMPLETED, canExportWork = false))
        assertEquals(R.string.personal_uia_receipt_completed,
            personalUiaReceiptNotice(MobilePersonalUiaReceiptStatus.COMPLETED, canExportWork = true))
        assertEquals(R.string.personal_uia_receipt_unknown,
            personalUiaReceiptNotice(MobilePersonalUiaReceiptStatus.UNKNOWN, canExportWork = false))
        assertEquals(R.string.personal_uia_receipt_committed,
            personalUiaReceiptNotice(MobilePersonalUiaReceiptStatus.USER_COMMITTED, canExportWork = false))
    }

    @Test
    fun aWritingFailurePointsToReadingWithoutClaimingThatCapabilityWasGranted() {
        assertEquals(R.string.personal_uia_writing_unavailable, personalUiaHistoryUnavailable(interactive = true))
        assertEquals(R.string.personal_uia_history_unavailable, personalUiaHistoryUnavailable(interactive = false))
    }
}
