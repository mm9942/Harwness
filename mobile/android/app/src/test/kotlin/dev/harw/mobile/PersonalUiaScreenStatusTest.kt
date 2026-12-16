package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import uniffi.harw_mobile_ffi.MobilePersonalUiaAvailability
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessage
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessageRole

class PersonalUiaScreenStatusTest {
    @Test
    fun aServerExcerptExplainsTheMissingTextEvenWhenOlderMessagesAreAvailable() {
        // A UTF-8 character may have crossed the server boundary, leaving a shorter prefix.
        val prefix = "x".repeat(16 * 1024 - 1)
        for (role in listOf(MobilePersonalUiaMessageRole.ASSISTANT, MobilePersonalUiaMessageRole.USER)) {
            val message = MobilePersonalUiaMessage(role, prefix, truncated = true, continuation = null)
            assertEquals(
                R.string.personal_uia_history_partial_with_older,
                personalUiaHistoryNotice(message, hasOlder = true),
            )
            assertEquals(R.string.personal_uia_history_partial, personalUiaHistoryNotice(message, hasOlder = false))
        }
    }

    @Test
    fun aCompleteReplyAtTheByteLimitHasNoExcerptNotice() {
        val reply = MobilePersonalUiaMessage(
            MobilePersonalUiaMessageRole.ASSISTANT,
            "x".repeat(16 * 1024),
            truncated = false,
            continuation = null,
        )
        assertNull(personalUiaHistoryNotice(reply, hasOlder = true))
        assertNull(personalUiaHistoryNotice(reply, hasOlder = false))
    }

    @Test
    fun verifiedPresentationAndCurrentCheckKeepTheirPriority() {
        val history = R.string.personal_uia_writing_unavailable
        assertEquals(
            R.string.personal_uia_presentation_available,
            personalUiaScreenStatus(MobilePersonalUiaAvailability.AVAILABLE, true, true, history, true),
        )
        assertEquals(R.string.personal_uia_checking, personalUiaScreenStatus(null, true, true, history, true))
        assertEquals(R.string.personal_uia_check_failed, personalUiaScreenStatus(null, false, true, history, true))
    }

    @Test
    fun unverifiedPresentationShowsTheActualFailureOrConnectionRequirement() {
        val history = R.string.personal_uia_writing_unavailable
        assertEquals(history, personalUiaScreenStatus(null, false, false, history, true))
        assertEquals(R.string.personal_uia_requires_onion, personalUiaScreenStatus(null, false, false, null, false))
        assertEquals(R.string.personal_uia_unavailable, personalUiaScreenStatus(null, false, false, null, true))
    }
}
