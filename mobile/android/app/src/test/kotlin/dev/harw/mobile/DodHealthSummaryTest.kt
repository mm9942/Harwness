package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileDodDispatchEvent
import uniffi.harw_mobile_ffi.MobileDodJournal
import uniffi.harw_mobile_ffi.MobileDodSensor

class DodHealthSummaryTest {
    @Test fun sensorCountsOnlyUseReportedRowsAndKeepTruncation() {
        val rows = listOf(
            MobileDodSensor("a", "bound", null, null, null, null),
            MobileDodSensor("b", "unknown", null, null, null, null),
        )
        assertEquals(DodReportedSensors(1, 2, true), dodReportedSensors("readable", rows, true))
        assertEquals(1, dodReportedSensors("readable", rows, false)?.attention)
        assertNull(dodReportedSensors("readable", emptyList(), false))
        assertNull(dodReportedSensors("unreadable", rows, false))
    }

    @Test fun producerSeveritiesCoverExactlyTheVisibleRowsIncludingUnrecognizedValues() {
        val rows = listOf("critical", "high", "high", "medium", "low", "info", "future-value")
        val page = dodFindingSummary("system", "readable", false, false, rows)
        assertEquals(DodFindingPageScope.Partial, page.scope)
        assertEquals(rows.size, page.size)
        assertEquals(mapOf("critical" to 1, "high" to 2, "medium" to 1, "low" to 1, "info" to 1, "other" to 1), page.counts)
        assertEquals(0, dodFindingSummary("system", "readable", true, false, listOf("low"))["critical"])
    }

    @Test fun missingOrEmptyPagesNeedIndependentEvidenceOfAnEmptyExport() {
        fun scope(source: String, state: String, complete: Boolean, verified: Boolean) =
            dodFindingSummary(source, state, complete, verified, emptyList()).scope
        assertEquals(DodFindingPageScope.VerifiedEmpty, scope("system", "missing", false, true))
        assertEquals(DodFindingPageScope.Unavailable, scope("system", "missing", false, false))
        assertEquals(DodFindingPageScope.Unavailable, scope("unverified", "missing", false, true))
        assertEquals(DodFindingPageScope.Unavailable, scope("system", "unreadable", false, true))
        assertEquals(DodFindingPageScope.Partial, scope("system", "readable", false, false))
        assertEquals(DodFindingPageScope.Recent, scope("system", "readable", true, false))
    }

    @Test fun journalCountsDistinctMembershipsOnlyOnTheDisplayedPage() {
        fun row(sequence: ULong, kind: String, id: ULong?) =
            MobileDodDispatchEvent(sequence, 10L, kind, "fixture", null, null, id, null, null)
        val rows = listOf(
            row(97uL, "grouped", 4uL), row(98uL, "grouped", 4uL),
            row(99uL, "grouped", 9uL), row(100uL, "queued", null),
        )
        val journal = MobileDodJournal(56u, 100uL, 100uL, true, false, rows)
        val groups = dodIncidentMemberships(journal).orEmpty()
        assertEquals(2, groups.size)
        assertEquals(2, groups[4uL]?.size)
        assertEquals(0, dodIncidentMemberships(journal.copy(rows = rows.takeLast(1)))?.size)
        assertNull(dodIncidentMemberships(null))
    }
}
