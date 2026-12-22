package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileDodFinding

class DodFindingFilterTest {
    private fun finding(
        id: String, severity: String, sensor: String?, summary: String = "observed", digest: String? = null,
    ) = MobileDodFinding(
        id = id, rule = "rule-$id", severity = severity, observedUnix = 100L, summary = summary,
        instance = "host", sequence = 1uL, scopeObfuscated = false, basis = "inference",
        sensor = sensor, recordDigest = digest,
    )

    private val rows = listOf(
        finding("a", "critical", "auth", "Failed root login"),
        finding("b", "high", "cpu", "Load spike", "DIGEST-b"),
        finding("c", "high", "auth", "Failed user login"),
        finding("d", "future-value", null),
        finding("e", "notice", "cpu"),
    )

    private fun visible(filter: DodFindingFilter, sensor: String? = null) =
        dodVisibleFindings(rows, sensor, filter) { if (it == R.string.dod_status_high) "Hoch" else "translated" }
            .map { it.id }

    @Test fun anEmptyFilterKeepsTheLoadedPageInOrder() {
        assertEquals(listOf("a", "b", "c", "d", "e"), visible(DodFindingFilter()))
        assertEquals(listOf("a", "b", "c", "d", "e"), visible(DodFindingFilter(" \t\n")))
        assertFalse(DodFindingFilter(" \t\n").active)
        assertTrue(DodFindingFilter("login").active)
        assertTrue(DodFindingFilter(severity = DodSeverityFilter.Low).active)
    }

    @Test fun everySeverityIsReachableThroughExactlyOneClass() {
        assertEquals(listOf("b", "c"), visible(DodFindingFilter(severity = DodSeverityFilter.High)))
        assertEquals(listOf("d", "e"), visible(DodFindingFilter(severity = DodSeverityFilter.Other)))
        for (value in listOf("critical", "high", "medium", "low", "info", "notice", "unknown", "")) {
            assertEquals(value, 1, DodSeverityFilter.entries.count { it != DodSeverityFilter.All && it.accepts(value) })
            assertTrue(DodSeverityFilter.All.accepts(value))
        }
    }

    @Test fun searchSeverityAndSensorAllHaveToMatch() {
        val failedHigh = DodFindingFilter("failed LOGIN", DodSeverityFilter.High)
        assertEquals(listOf("a", "c"), visible(DodFindingFilter("failed LOGIN")))
        assertEquals(listOf("c"), visible(failedHigh))
        assertEquals(listOf("c"), visible(failedHigh, sensor = "auth"))
        assertEquals(emptyList<String>(), visible(failedHigh, sensor = "cpu"))
        assertEquals(emptyList<String>(), visible(DodFindingFilter("failed spike")))
    }

    @Test fun searchCoversTheRuleDigestSensorAndTranslatedSeverity() {
        assertEquals(listOf("d"), visible(DodFindingFilter("rule-d")))
        assertEquals(listOf("b"), visible(DodFindingFilter("digest-B")))
        assertEquals(listOf("b", "e"), visible(DodFindingFilter("cpu")))
        assertEquals(listOf("b", "c"), visible(DodFindingFilter("hoch")))
        assertEquals(listOf("d"), visible(DodFindingFilter("future")))
    }
}
