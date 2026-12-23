package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileDodFindingAttribution
import uniffi.harw_mobile_ffi.MobileDodOrigin
import uniffi.harw_mobile_ffi.MobileDodOriginFact

class DodOriginTest {
    private val order = listOf(
        "process", "service", "container", "user", "bind_address", "port", "protocol", "remote_address", "path",
        "host", "sensor",
    )

    private fun fact(kind: String, value: String? = "value-$kind", certainty: String = "observed") =
        MobileDodOriginFact(kind = kind, value = value, certainty = certainty, reason = null)

    private fun gap(kind: String, reason: String?) =
        MobileDodOriginFact(kind = kind, value = null, certainty = "unknown", reason = reason)

    private fun origin(vararg facts: MobileDodOriginFact) =
        MobileDodOrigin(facts = facts.toList(), firstSeenUnix = null, occurrences = null)

    private fun rows(vararg facts: MobileDodOriginFact): DodOriginRows = dodOriginRows(origin(*facts))!!

    private fun headline(vararg facts: MobileDodOriginFact) = dodOriginHeadline(rows(*facts)).map { it.kind }

    private fun attribution(uid: UInt? = null, command: String? = null) = MobileDodFindingAttribution(
        uid = uid, pid = null, command = command, cgroupKid = null, cgroupDigest = null, startBoottimeNs = null,
    )

    @Test fun factsComeInReadingOrderWithUnknownKindsLast() {
        val shuffled = listOf(
            fact("unknown", "first"), fact("sensor"), fact("path"), fact("port"), fact("user"), fact("process"),
            fact("unknown", "second"), fact("host"), fact("remote_address"), fact("protocol"), fact("bind_address"),
            fact("container"), fact("service"),
        )
        val known = rows(*shuffled.toTypedArray()).known
        assertEquals(order + listOf("unknown", "unknown"), known.map { it.kind })
        assertEquals(listOf("first", "second"), known.takeLast(2).map { it.value })
    }

    @Test fun onlyObservedAndDerivedValuesAreKnown() {
        val result = rows(
            fact("process", "demo"), fact("user", "uid 0", "derived"), fact("port", "SECRET-1", "unknown"),
            fact("path", "SECRET-2", "guessed"), fact("host", " \n"), fact("sensor", null),
        )
        assertEquals(
            listOf(DodOriginFact("process", "demo", false), DodOriginFact("user", "uid 0", true)), result.known,
        )
        assertEquals(listOf(DodOriginGap(listOf("port", "path", "host", "sensor"), null)), result.missing)
        assertFalse(result.toString().contains("SECRET"))
    }

    @Test fun everyReasonIsKeptAndTheKnownOnesHaveAText() {
        val reasons = listOf(
            "no_permission", "process_ended", "not_reported", "several_sources", "withheld", "unverified_source",
            "other",
        )
        for (reason in reasons) {
            assertEquals(listOf(DodOriginGap(listOf("process"), reason)), rows(gap("process", reason)).missing)
            assertNotNull(reason, dodReasonText(reason))
        }
        assertEquals("future_reason", rows(gap("process", "future_reason")).missing.single().reason)
        assertNull(rows(gap("process", null)).missing.single().reason)
    }

    @Test fun missingFactsAreGroupedByReason() {
        val result = rows(
            gap("path", "not_reported"), gap("container", "several_sources"), gap("process", "several_sources"),
            gap("service", "several_sources"), gap("process", "several_sources"),
        )
        assertEquals(
            listOf(
                DodOriginGap(listOf("process", "service", "container"), "several_sources"),
                DodOriginGap(listOf("path"), "not_reported"),
            ),
            result.missing,
        )
        assertEquals(emptyList<DodOriginFact>(), result.known)
    }

    @Test fun withoutFactsOnlyTheAttributionCanBeSearched() {
        for (absent in listOf(null, origin())) {
            assertNull(dodOriginRows(absent))
            assertEquals(listOf("demo", "0"), dodOriginSearchValues(absent, attribution(0u, "demo")))
            assertEquals(listOf("1000"), dodOriginSearchValues(absent, attribution(1000u, " \n")))
            assertEquals(emptyList<String>(), dodOriginSearchValues(absent, null))
        }
        val present = origin(gap("process", "no_permission"), fact("port", "8080"))
        assertEquals(listOf("8080"), dodOriginSearchValues(present, attribution(0u, "demo")))
    }

    @Test fun everyKnownKindHasItsOwnLabel() {
        val kinds = order + "unknown"
        assertEquals(kinds.size, kinds.mapNotNull { dodOriginKindLabel(it) }.toSet().size)
        assertEquals(R.string.dod_origin_other, dodOriginKindLabel("unknown"))
        assertNull(dodOriginKindLabel("future_kind"))
    }

    @Test fun theHeadlineNamesTheSourceInAFewFacts() {
        assertEquals(
            listOf("process", "user", "port"),
            headline(
                fact("host"), fact("sensor"), fact("port"), fact("protocol"), fact("bind_address"), fact("user"),
                fact("service"), fact("process"),
            ),
        )
        assertEquals(listOf("service"), headline(gap("process", "no_permission"), fact("service"), fact("container")))
        assertEquals(listOf("process", "remote_address"), headline(fact("remote_address"), fact("process")))
        assertEquals(listOf("path"), headline(fact("path"), fact("sensor")))
        assertEquals(listOf("sensor"), headline(fact("host"), fact("sensor")))
        assertEquals(listOf("host"), headline(fact("host"), gap("sensor", null)))
        assertEquals(emptyList<String>(), headline(gap("process", "other")))
    }

    @Test fun valuesStayCompleteAndHiddenCharactersBecomeVisible() {
        val long = "x".repeat(300)
        assertEquals(long, rows(fact("path", long)).known.single().value)
        assertEquals("a\\u{202e}b", rows(fact("path", "a\u202eb")).known.single().value)
        assertEquals("\\u{001b}[31m\\u{000a}", dodVisibleText("\u001b[31m\n"))
        assertEquals("\\u{2028}\\u{e0041}", dodVisibleText("\u2028\udb40\udc41"))
        for (unchanged in listOf("\u05e9\u05dc\u05d5\u05dd", "\\u{202e}", "C:\\dir \"name\"", "\ud83d\ude00", "")) {
            assertEquals(unchanged, dodVisibleText(unchanged))
        }
    }
}
