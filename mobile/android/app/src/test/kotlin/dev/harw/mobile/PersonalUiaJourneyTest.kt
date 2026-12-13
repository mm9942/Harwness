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
