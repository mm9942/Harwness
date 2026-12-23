package dev.harw.mobile

import java.io.File
import javax.xml.parsers.DocumentBuilderFactory
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.w3c.dom.Element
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

    private fun sensor(id: String, state: String, detail: MobileDodSensorDetail? = null, reason: String? = null) =
        MobileDodSensor(id, state, null, null, null, reason, detail)

    @Test fun sensorsAreGroupedByNeedAndThenByFamily() {
        val sections = dodSensorSections(listOf(
            sensor("thermal-0", "not_present", detail(family = "thermal")),
            sensor("scanreport-0", "degraded", detail(family = "integrity", configured = false)),
            sensor("legacy", "bound"), sensor("future", "bound", detail(family = "future-value")),
            sensor("net-b", "bound", detail(family = "network")), sensor("unreported", "bound", detail()),
            sensor("newer", "bound", detail(family = "unknown")), sensor("cpu-0", "bound", detail(family = "cpu")),
            sensor("net-a", "bound", detail(family = "network")),
            sensor("audit-auth-ipc", "degraded", detail(family = "probe", configured = true), "unsupported"),
            sensor("memory-0", "retrying", detail(family = "memory", configured = true)),
        ))
        assertEquals(
            listOf(
                DodSensorGroup.NeedsAttention to listOf("memory-0", "audit-auth-ipc"),
                DodSensorGroup.Working to listOf("cpu-0", "net-b", "net-a", "future", "newer", "legacy", "unreported"),
                DodSensorGroup.NotConfigured to listOf("scanreport-0"),
                DodSensorGroup.NotAvailable to listOf("thermal-0"),
            ),
            sections.map { (group, rows) -> group to rows.map { it.id } },
        )
        assertEquals(0, dodSensorSections(emptyList()).size)
    }

    @Test fun redNeedsACurrentReportAndASensorThatIsKnownToBeExpected() {
        val none = emptySet<String>()
        val configured = detail(configured = true)
        val failed = sensor("cpu-0", "degraded", configured)
        val older = sensor("cpu-0", "degraded")
        assertEquals(DodTone.Action, dodSensorTone(failed, false, none))
        assertEquals(DodTone.Action, dodSensorTone(older, false, setOf("cpu-0")))
        assertEquals(DodTone.Attention, dodSensorTone(older, false, none))
        assertEquals(DodTone.Attention, dodSensorTone(older, false, setOf("memory-0")))
        for (state in listOf("retrying", "unknown", "future-state")) {
            assertEquals(state, DodTone.Attention, dodSensorTone(sensor("cpu-0", state, configured), false, setOf("cpu-0")))
        }
        val bound = sensor("cpu-0", "bound", configured)
        assertEquals(DodTone.Good, dodSensorTone(bound, false, none))
        for (stale in listOf(true, null)) {
            assertEquals(DodTone.Neutral, dodSensorTone(bound, stale, none))
            assertEquals(DodTone.Attention, dodSensorTone(failed, stale, setOf("cpu-0")))
        }
        for (stale in listOf(true, false, null)) {
            assertEquals(DodTone.Neutral, dodSensorTone(sensor("gpu-0", "not_present", configured), stale, setOf("gpu-0")))
            assertEquals(
                DodTone.Neutral, dodSensorTone(sensor("gpu-0", "degraded", detail(configured = false)), stale, none),
            )
        }
    }

    @Test fun everyStateIsNamedInPlainWords() {
        for ((state, text) in listOf(
            "bound" to R.string.dod_look_tone_good, "retrying" to R.string.dod_sensors_state_retrying,
            "degraded" to R.string.dod_sensors_state_degraded, "unknown" to R.string.dod_sensors_state_unknown,
            "future-state" to R.string.dod_sensors_state_unknown,
            "not_present" to R.string.dod_sensors_group_not_available,
        )) assertEquals(state, text, dodSensorStateText(sensor("cpu-0", state)))
        assertEquals(
            R.string.dod_sensors_group_not_configured,
            dodSensorStateText(sensor("cpu-0", "degraded", detail(configured = false))),
        )
    }

    @Test fun everySensorThatIsNotWorkingHasAnExplanation() {
        fun explained(state: String, reason: String? = null, configured: Boolean? = true) =
            dodSensorExplanation(sensor("gpu-0", state, detail(configured = configured), reason))
        assertEquals(R.string.dod_look_reason_virtual_machine, explained("not_present", "virtual_machine"))
        assertEquals(R.string.dod_sensors_absent, explained("not_present"))
        assertEquals(R.string.dod_sensors_not_configured, explained("degraded", "permanent", configured = false))
        assertEquals(R.string.dod_sensors_retrying, explained("retrying"))
        assertEquals(R.string.dod_look_reason_retries_exhausted, explained("degraded", "retries_exhausted"))
        assertEquals(R.string.dod_look_reason_unsupported, explained("degraded", "unsupported"))
        assertEquals(R.string.dod_sensors_reason_missing, explained("degraded"))
        assertEquals(R.string.dod_sensors_reason_missing, explained("unknown", " "))
        assertEquals(R.string.dod_sensors_reason_unknown, explained("degraded", "future-reason"))
        assertEquals(R.string.dod_sensors_counts_missing, explained("bound"))
        assertNull(dodSensorExplanation(sensor("cpu-0", "bound").copy(readings = 0uL, errors = 0uL)))
    }

    @Test fun onlyTheFixedSensorsHaveANameOfTheirOwn() {
        val fixed = listOf(
            "cpu-0", "memory-0", "thermal-0", "gpu-0", "blockio-0", "cgroup-0", "listener-0", "netcounters-0",
            "workspace-drift-0", "scanreport-0", "advisory-0", "audit-auth-ipc",
        ).map { dodSensorText(it, null) }
        assertTrue(fixed.all { it?.exact == true })
        assertEquals(fixed.size, fixed.map { it?.name }.toSet().size)
        assertEquals(
            DodSensorText(R.string.dod_detail_family_cpu, R.string.dod_sensors_watches_cpu, false),
            dodSensorText("cpu-1", "cpu"),
        )
        for (id in listOf("container-machine", "container-system")) {
            assertEquals(false, dodSensorText(id, "container")?.exact)
        }
        for (family in listOf(
            "cpu", "memory", "thermal", "gpu", "block_io", "process_cgroup", "network", "integrity", "container",
            "advisory", "probe", "sandbox",
        )) assertEquals(family, false, dodSensorText("future", family)?.exact)
        for (family in listOf("future-value", "unknown", null)) assertNull(dodSensorText("future", family))
    }

    private fun texts(folder: String): List<Pair<String, String>> {
        val nodes = DocumentBuilderFactory.newInstance().newDocumentBuilder()
            .parse(File("src/main/res/$folder/dod_sensors_page.xml")).documentElement.childNodes
        return (0 until nodes.length).mapNotNull { nodes.item(it) as? Element }
            .map { it.getAttribute("name") to it.textContent }
    }

    @Test fun everyLanguageHasTheSameSensorTexts() {
        val placeholder = Regex("""%[0-9]+[$][a-z]""")
        fun placeholders(text: String) = placeholder.findAll(text).map { it.value }.sorted().toList()
        val english = texts("values")
        val expected = english.toMap().mapValues { placeholders(it.value) }
        assertTrue("No texts found", english.isNotEmpty())
        for (folder in listOf("values", "values-de", "values-es", "values-fr")) {
            val entries = texts(folder)
            assertEquals("$folder duplicates", entries.size, entries.toMap().size)
            assertEquals(folder, english.map { it.first }.sorted(), entries.map { it.first }.sorted())
            for ((key, text) in entries) {
                assertTrue("$folder $key prefix", key.startsWith("dod_sensors_"))
                assertTrue("$folder $key is blank", text.isNotBlank())
                assertEquals("$folder $key", expected[key], placeholders(text))
                assertTrue("$folder $key has a stray percent sign", '%' !in placeholder.replace(text, ""))
            }
        }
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
