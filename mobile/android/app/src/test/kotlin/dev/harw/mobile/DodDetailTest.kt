package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileDodFinding
import uniffi.harw_mobile_ffi.MobileDodFindingAttribution
import uniffi.harw_mobile_ffi.MobileDodSensor
import uniffi.harw_mobile_ffi.MobileDodSensorDetail
import uniffi.harw_mobile_ffi.MobileDodSensorTransition

class DodDetailTest {
    private fun detail(
        family: String? = null, capability: String? = null, configured: Boolean? = null, provenance: String? = null,
        lastPollUnix: Long? = null, dropped: ULong? = null, history: List<MobileDodSensorTransition>? = null,
    ) = MobileDodSensorDetail(
        family = family, capability = capability, configured = configured, provenance = provenance,
        lastPollUnix = lastPollUnix, dropped = dropped, history = history,
    )

    private fun attribution(
        uid: UInt? = null, pid: UInt? = null, command: String? = null, cgroupKid: ULong? = null,
        cgroupDigest: String? = null, startBoottimeNs: ULong? = null,
    ) = MobileDodFindingAttribution(
        uid = uid, pid = pid, command = command, cgroupKid = cgroupKid, cgroupDigest = cgroupDigest,
        startBoottimeNs = startBoottimeNs,
    )

    private fun row(detail: MobileDodSensorDetail, label: Int) = dodSensorDetailRows(detail).single { it.label == label }

    @Test fun anEmptySensorDetailIsUnknownInEveryRow() {
        assertEquals(
            listOf(
                DodDetailRow(R.string.dod_detail_family),
                DodDetailRow(R.string.dod_detail_capability),
                DodDetailRow(R.string.dod_detail_configured, valueLabel = R.string.dod_status_unknown),
                DodDetailRow(R.string.dod_detail_provenance),
                DodDetailRow(R.string.dod_detail_last_poll),
                DodDetailRow(R.string.dod_detail_dropped),
            ),
            dodSensorDetailRows(detail()),
        )
        assertNull(dodSensorHistory(detail()))
    }

    @Test fun reportedValuesStayDistinctFromUnknown() {
        assertEquals("0", row(detail(dropped = 0uL), R.string.dod_detail_dropped).value)
        assertEquals(R.string.dod_live_no, row(detail(configured = false), R.string.dod_detail_configured).valueLabel)
        assertEquals(R.string.dod_live_yes, row(detail(configured = true), R.string.dod_detail_configured).valueLabel)
        assertEquals("1970-01-01T00:00:18Z", row(detail(lastPollUnix = 18L), R.string.dod_detail_last_poll).value)
        assertNull(row(detail(lastPollUnix = Long.MAX_VALUE), R.string.dod_detail_last_poll).value)
        assertEquals("read-proc-stat", row(detail(capability = "read-proc-stat"), R.string.dod_detail_capability).value)
        assertNull(row(detail(capability = " "), R.string.dod_detail_capability).value)
    }

    @Test fun everyKnownKeyHasItsOwnTranslation() {
        val families = listOf(
            "cpu", "memory", "thermal", "gpu", "block_io", "process_cgroup", "network", "integrity", "container",
            "advisory", "probe", "sandbox", "unknown",
        )
        val sources = listOf("procfs", "sysfs", "cgroupfs", "local_files", "probe_ipc", "unknown")
        assertEquals(families.size, families.mapNotNull { dodSensorFamilyLabel(it) }.toSet().size)
        assertEquals(sources.size, sources.mapNotNull { dodSensorProvenanceLabel(it) }.toSet().size)
        assertEquals(R.string.dod_health_family_other, dodSensorFamilyLabel("unknown"))
        assertEquals(R.string.dod_status_unknown, dodSensorProvenanceLabel("unknown"))
    }

    @Test fun sensorsAreGroupedByFamilyWithOtherAndUnknownLast() {
        fun sensor(id: String, detail: MobileDodSensorDetail?) =
            MobileDodSensor(id, "bound", null, null, null, null, detail)
        val groups = dodSensorGroups(listOf(
            sensor("legacy", null), sensor("future", detail(family = "future-value")),
            sensor("net-b", detail(family = "network")), sensor("unreported", detail()),
            sensor("newer", detail(family = "unknown")), sensor("cpu-0", detail(family = "cpu")),
            sensor("net-a", detail(family = "network")),
        ))
        assertEquals(
            listOf(
                R.string.dod_detail_family_cpu to listOf("cpu-0"),
                R.string.dod_detail_family_network to listOf("net-b", "net-a"),
                R.string.dod_health_family_other to listOf("future", "newer"),
                R.string.dod_health_family_unknown to listOf("legacy", "unreported"),
            ),
            groups.map { (label, rows) -> label to rows.map { it.id } },
        )
        assertEquals(0, dodSensorGroups(emptyList()).size)
    }

    @Test fun aFutureKeyStaysVisibleAsRawText() {
        for (key in listOf("future-value", null)) {
            assertNull(dodSensorFamilyLabel(key))
            assertNull(dodSensorProvenanceLabel(key))
        }
        val future = detail(family = "future-value", provenance = "future-source")
        assertEquals(DodDetailRow(R.string.dod_detail_family, "future-value"), row(future, R.string.dod_detail_family))
        assertEquals(
            DodDetailRow(R.string.dod_detail_provenance, "future-source"), row(future, R.string.dod_detail_provenance),
        )
    }

    @Test fun historyShowsTheNewestChangeFirst() {
        val older = MobileDodSensorTransition(atUnix = 3L, state = "bound", reason = null)
        val newer = MobileDodSensorTransition(atUnix = 9L, state = "degraded", reason = "read failed")
        assertEquals(emptyList<MobileDodSensorTransition>(), dodSensorHistory(detail(history = emptyList())))
        assertEquals(listOf(newer, older), dodSensorHistory(detail(history = listOf(older, newer))))
    }

    @Test fun attributionKeepsRootAndUnknownApart() {
        val labels = listOf(
            R.string.dod_attribution_uid, R.string.dod_attribution_pid, R.string.dod_attribution_start,
            R.string.dod_attribution_command,
            R.string.dod_status_cgroup, R.string.dod_attribution_cgroup_digest,
        )
        assertEquals(labels.map { DodDetailRow(it) }, dodAttributionRows(attribution()))
        assertEquals("0", dodAttributionRows(attribution(uid = 0u)).first().value)
        val full = dodAttributionRows(attribution(1000u, 42u, "sshd", 7uL, "digest", 9uL))
        assertEquals(labels, full.map { it.label })
        assertEquals(listOf("1000", "42", "9", "sshd", "7", "digest"), full.map { it.value })
        assertEquals(labels.map { DodDetailRow(it) }, dodAttributionRows(attribution(command = " ")))
    }

    @Test fun anOlderHostReportsNeitherDetailNorAttribution() {
        assertNull(MobileDodSensor("cpu", "bound", null, null, null, null).detail)
        val finding = MobileDodFinding(
            id = "a", rule = "rule", severity = "high", observedUnix = 100L, summary = "observed", instance = "host",
            sequence = 1uL, scopeObfuscated = false, basis = "inference", sensor = "cpu", recordDigest = null,
        )
        assertNull(finding.attribution)
    }
}
