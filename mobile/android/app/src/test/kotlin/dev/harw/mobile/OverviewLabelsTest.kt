package dev.harw.mobile

import java.time.ZoneOffset
import java.util.Locale
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.ManageEffect
import uniffi.harw_mobile_ffi.ManageRunResult
import uniffi.harw_mobile_ffi.MobileException

class OverviewLabelsTest {
    private fun result(effect: ManageEffect, text: String) = ManageRunResult(
        ok = effect != ManageEffect.REFUSED,
        text = text,
        dataJson = null,
        dataTruncated = false,
        effect = effect,
        reasonCode = null,
        stepup = null,
    )

    @Test fun knownCodesHaveLabelsAndUnknownCodesStayRaw() {
        for (state in listOf("queued", "running", "blocked", "succeeded", "failed", "timed_out", "cancelled")) {
            assertNotNull(state, jobStateLabel(state))
        }
        for (state in listOf("running", "waiting", "done", "failed")) assertNotNull(state, agentStateLabel(state))
        for (event in listOf("submitted", "claimed", "heartbeat", "cancelled", "succeeded", "failed", "blocked")) {
            assertNotNull(event, jobEventLabel(event))
        }
        assertNull(jobStateLabel("paused"))
        assertNull(agentStateLabel("paused"))
        assertNull(jobEventLabel("paused"))
    }

    @Test fun everyFilteredStateHasALabelAndTheFirstFilterShowsAll() {
        assertTrue(JOB_FILTERS.first().states.isEmpty())
        for (state in JOB_FILTERS.flatMap { it.states }) assertNotNull(state, jobStateLabel(state))
    }

    @Test fun refusalsKeepTheHostTextAndFallBackWhenBlank() {
        assertNull(resultFailure(result(ManageEffect.NEXT_SESSION, "done"), "fallback"))
        assertEquals("not allowed", resultFailure(result(ManageEffect.REFUSED, "not allowed"), "fallback"))
        assertEquals("fallback", resultFailure(result(ManageEffect.REFUSED, " "), "fallback"))
    }

    @Test fun onlyDefiniteRefusalsOmitTheUnconfirmedHint() {
        fun failure(cause: Throwable?) = actionFailure(IllegalStateException("host", cause), "unconfirmed")
        for (cause in listOf(MobileException.Denied("no"), MobileException.Busy("later"))) {
            assertEquals("host", failure(cause))
        }
        for (cause in listOf(
            MobileException.Disconnected(), MobileException.Revoked(), MobileException.Transport("deadline"),
            MobileException.Ambiguous("sent"), MobileException.Session("unverified reply"), null,
        )) {
            assertEquals("host\nunconfirmed", failure(cause))
        }
        assertEquals("unconfirmed", actionFailure(IllegalStateException(" "), "unconfirmed"))
    }

    @Test fun stampsFollowTheGivenLocale() {
        assertNotEquals(
            formatStamp(0L, Locale.US, ZoneOffset.UTC),
            formatStamp(0L, Locale.GERMANY, ZoneOffset.UTC),
        )
    }
}
