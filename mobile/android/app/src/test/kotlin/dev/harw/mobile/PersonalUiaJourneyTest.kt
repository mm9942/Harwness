package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Test
import uniffi.harw_mobile_ffi.MobilePersonalUiaReceiptStatus

class PersonalUiaJourneyTest {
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
