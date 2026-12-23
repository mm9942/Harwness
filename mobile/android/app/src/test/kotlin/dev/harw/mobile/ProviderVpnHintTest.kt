package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Test
import uniffi.harw_mobile_ffi.ValidationOutcome

class ProviderVpnHintTest {
    @Test
    fun onlyARealAppliedBlockOnAnUnreachableDirectXaiRouteExplainsTheFailure() {
        for (api in listOf(28, 29, 35)) {
            for (outcome in ValidationOutcome.values()) {
                for (direct in listOf(true, false)) {
                    for (applied in listOf(true, false)) {
                        val expected = api >= 29 && outcome == ValidationOutcome.UNREACHABLE && direct && applied
                        assertEquals(expected, showXaiVpnHint(api, outcome, direct, applied))
                    }
                }
            }
        }
    }
}
