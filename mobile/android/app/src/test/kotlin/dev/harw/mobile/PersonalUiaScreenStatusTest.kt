package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Test
import uniffi.harw_mobile_ffi.MobilePersonalUiaAvailability

class PersonalUiaScreenStatusTest {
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
