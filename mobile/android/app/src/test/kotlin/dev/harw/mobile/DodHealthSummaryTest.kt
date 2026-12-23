package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileDodDispatchEvent
import uniffi.harw_mobile_ffi.MobileDodJournal
import uniffi.harw_mobile_ffi.MobileDodSensor
import uniffi.harw_mobile_ffi.MobileDodSensorDetail

class DodHealthSummaryTest {
    private fun sensor(id: String, state: String, configured: Boolean?) = MobileDodSensor(
        id, state, null, null, null, null,
        MobileDodSensorDetail(
            family = null, capability = null, configured = configured, provenance = null,
            lastPollUnix = null, dropped = null, history = null,
        ),
    )

    @Test
    fun healthAgeIncludesTheTripAndAnUnchangedPageCannotRefreshItsOwnDeadline() {
        assertEquals(120_001L, dodHealthRemaining(100, 100, 0))
        assertEquals(1L, dodHealthRemaining(121, 1, 0))
        assertEquals(0L, dodHealthRemaining(121, 1, 1))
        assertEquals(0L, dodHealthRemaining(120, 1, 1_001))
        assertEquals(0L, dodHealthRemaining(100, 101, 0))
        assertEquals(0L, dodHealthRemaining(100, null, 0))
        assertEquals(0L, dodHealthRemaining(100, 100, -1))
        assertEquals(0L, dodHealthRemaining(Long.MAX_VALUE, 1, 0))
    }

    @Test
    fun onlyACompleteCurrentRosterCanIdentifyMissingSensors() {
        val degraded = MobileDodSensor("cpu", "degraded", null, null, null, null)
        val rows = listOf(degraded, degraded.copy(id = "CPU"))
        val expected = listOf("cpu", "auth")
        assertEquals(
            DodSensorInventory(2, 1, listOf("auth")),
            dodSensorInventory("system", "readable", false, false, expected, rows),
        )
        assertEquals(DodSensorInventory(0, 0, emptyList()),
            dodSensorInventory("system", "readable", false, false, emptyList(), emptyList()))
        assertNull(dodSensorInventory("system", "readable", true, false, expected, rows))
        assertNull(dodSensorInventory("system", "readable", null, false, expected, rows))
        assertNull(dodSensorInventory("system", "readable", false, true, expected, rows))
        assertNull(dodSensorInventory("system", "readable", false, false, null, rows))
        assertNull(dodSensorInventory("system", "readable", false, false, expected, rows + degraded))
        assertNull(dodSensorInventory("unverified", "readable", false, false, expected, rows))
    }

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

    @Test fun missingHardwareNeedsNoAttentionButAFaultStillDoes() {
        val rows = listOf(
            MobileDodSensor("cpu-0", "bound", null, null, null, null),
            MobileDodSensor("thermal-0", "not_present", null, null, null, "virtual_machine"),
        )
        assertEquals(0, dodReportedSensors("readable", rows, false)?.attention)
        for (state in listOf("degraded", "unknown")) {
            val fault = MobileDodSensor("gpu-0", state, null, null, null, null)
            assertEquals(1, dodReportedSensors("readable", rows + fault, false)?.attention)
        }
    }

    @Test fun onlyAnExplicitStatementOfTheHostMakesASensorNeutral() {
        for (configured in listOf(true, false, null)) {
            assertEquals(DodSensorGroup.Working, dodSensorGroup(sensor("cpu-0", "bound", configured)))
            assertEquals(DodSensorGroup.NotAvailable, dodSensorGroup(sensor("cpu-0", "not_present", configured)))
        }
        for (state in listOf("degraded", "retrying", "unknown", "future-state")) {
            assertEquals(state, DodSensorGroup.NotConfigured, dodSensorGroup(sensor("cpu-0", state, false)))
            assertEquals(state, DodSensorGroup.NeedsAttention, dodSensorGroup(sensor("cpu-0", state, true)))
            assertEquals(state, DodSensorGroup.NeedsAttention, dodSensorGroup(sensor("cpu-0", state, null)))
            val older = MobileDodSensor("cpu-0", state, null, null, null, null)
            assertEquals(state, DodSensorGroup.NeedsAttention, dodSensorGroup(older))
        }
    }

    @Test fun aSensorThatIsNotSetUpNeedsNoAttentionAndIsCountedOnce() {
        val virtual = listOf(sensor("cpu-0", "bound", true), sensor("thermal-0", "not_present", true))
        assertEquals(DodReportedSensors(1, 2, false, notPresent = 1), dodReportedSensors("readable", virtual, false))
        val counts = dodReportedSensors("readable", virtual + sensor("scanreport-0", "degraded", false), false)
        assertEquals(DodReportedSensors(1, 3, false, notPresent = 1, notConfigured = 1), counts)
        assertEquals(0, counts?.attention)
        assertEquals(1, counts?.applicable)
        val both = dodReportedSensors("readable", virtual + sensor("gpu-0", "not_present", false), false)
        assertEquals(DodReportedSensors(1, 3, false, notPresent = 2), both)
        assertEquals(0, both?.attention)
        assertEquals(1, both?.applicable)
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
