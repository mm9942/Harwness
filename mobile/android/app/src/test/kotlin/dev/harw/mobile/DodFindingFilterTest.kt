package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileDodFinding
import uniffi.harw_mobile_ffi.MobileDodFindingAttribution
import uniffi.harw_mobile_ffi.MobileDodOrigin
import uniffi.harw_mobile_ffi.MobileDodOriginFact

class DodFindingFilterTest {
    private fun finding(
        id: String, severity: String, sensor: String?, summary: String = "observed", digest: String? = null,
        rule: String = "rule-$id", origin: MobileDodOrigin? = null, attribution: MobileDodFindingAttribution? = null,
    ) = MobileDodFinding(
        id = id, rule = rule, severity = severity, observedUnix = 100L, summary = summary,
        instance = "host", sequence = 1uL, scopeObfuscated = false, basis = "inference",
        sensor = sensor, recordDigest = digest, attribution = attribution, origin = origin,
    )

    private fun fact(kind: String, value: String?, certainty: String = "observed", reason: String? = null) =
        MobileDodOriginFact(kind = kind, value = value, certainty = certainty, reason = reason)

    private fun origin(vararg facts: MobileDodOriginFact) =
        MobileDodOrigin(facts = facts.toList(), firstSeenUnix = null, occurrences = null)

    private fun attribution(uid: UInt?, command: String?) = MobileDodFindingAttribution(
        uid = uid, pid = null, command = command, cgroupKid = null, cgroupDigest = null, startBoottimeNs = null,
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

    @Test fun searchCoversTheOriginButNoMissingFact() {
        val reports = listOf(
            finding("a", "high", null, origin = origin(
                fact("remote_address", "192.0.2.7:443"), fact("user", "demo (uid 1000)", "derived"),
                fact("process", null, "unknown", "no_permission"),
            ), attribution = attribution(4711u, "hiddenname")),
            finding("b", "high", null, origin = origin(
                fact("service", "demo.service"), fact("path", "/tmp/unproven", "guessed"),
            )),
            finding("c", "high", null, attribution = attribution(0u, "oldtool")),
            finding("d", "high", null, rule = "listener-new"),
        )
        fun found(search: String) = dodVisibleFindings(reports, null, DodFindingFilter(search)) {
            if (it == R.string.dod_look_rule_listener_new_title) "Neuer offener Port" else "translated"
        }.map { it.id }
        assertEquals(listOf("a"), found("192.0.2.7"))
        assertEquals(listOf("a"), found("uid 1000"))
        assertEquals(listOf("b"), found("demo.service"))
        assertEquals(listOf("a", "b"), found("DEMO"))
        assertEquals(listOf("c"), found("oldtool"))
        assertEquals(listOf("d"), found("offener port"))
        for (missing in listOf("unproven", "no_permission", "hiddenname", "4711")) {
            assertEquals(missing, emptyList<String>(), found(missing))
        }
    }

    @Test fun onlyANewOrOpenReportAsksForAttention() {
        val now = 1_000_000L
        val day = 86_400L
        fun tone(severity: String, observed: Long, open: Boolean = false) =
            dodFindingTone(severity, observed, now, open)
        for (severity in listOf("critical", "high")) {
            assertEquals(DodTone.Action, tone(severity, now))
            assertEquals(DodTone.Action, tone(severity, now - day))
            assertEquals(DodTone.Neutral, tone(severity, now - day - 1L))
            assertEquals(DodTone.Action, tone(severity, 0L, open = true))
            assertEquals(DodTone.Action, tone(severity, now + day))
            assertEquals(DodTone.Action, tone(severity, Long.MAX_VALUE))
            assertEquals(DodTone.Neutral, tone(severity, Long.MIN_VALUE))
        }
        assertEquals(DodTone.Attention, tone("medium", now))
        assertEquals(DodTone.Neutral, tone("medium", now - day - 1L))
        assertEquals(DodTone.Attention, tone("medium", 0L, open = true))
        for (severity in listOf("low", "info", "future-value")) {
            assertEquals(DodTone.Neutral, tone(severity, now, open = true))
        }
    }
}
