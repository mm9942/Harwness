package dev.harw.mobile

import java.io.File
import javax.xml.parsers.DocumentBuilderFactory
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.w3c.dom.Element
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditState
import uniffi.harw_mobile_ffi.MobileDodDispatcher
import uniffi.harw_mobile_ffi.MobileDodDispatcherGap
import uniffi.harw_mobile_ffi.MobileDodFinding
import uniffi.harw_mobile_ffi.MobileDodInbox
import uniffi.harw_mobile_ffi.MobileDodQuestion
import uniffi.harw_mobile_ffi.MobileDodSensor
import uniffi.harw_mobile_ffi.MobileDodSensorDetail
import uniffi.harw_mobile_ffi.MobileDodSeverityCounts
import uniffi.harw_mobile_ffi.MobileDodSnapshot
import uniffi.harw_mobile_ffi.MobileDodTicket

class DodOverallStateTest {
    private val now = 100_000L
    private val following = MobileDodDispatcher("following", null, null, null, 0uL, 0uL)
    private val inbox = MobileDodInbox(
        "epoch", true, false, 0uL, 0u, 0u, 0u, now, emptyList(),
        emptyList(), null, null, false, null, null, null, emptyList(),
    )
    private val bound = MobileDodSensor("cpu", "bound", null, 1uL, 1uL, "fixture")
    private val snapshot = MobileDodSnapshot(
        now, "system", true, "unknown", "readable", now - 10L, 1u, false,
        listOf(bound), false, null, null,
        "readable", true, emptyList(), null, MobileDodDefenseAuditState.MISSING, null,
        null, null, inbox, false, null, expectedSensors = listOf("cpu"), dispatcher = following,
    )

    private val working = listOf(DodSourceState(DodSourceKind.Working, null, null, DodRankNeutral))
    private val sensors = DodSensorOverview(DodSensorCounts(1, 0, 0, 0), failed = 0, proven = true)
    private val questions = DodQuestionOverview(0u, urgent = false)
    private val reports = DodReportOverview(0, 0)

    private fun state(kind: DodSourceKind, rank: Int, reason: String? = null) =
        listOf(DodSourceState(kind, reason, null, rank))

    private fun MobileDodSnapshot.overall(refreshing: Boolean = false, at: Long = now) = dodOverallState(
        dodSourceStates(this, at), dodSensorOverview(this), dodQuestionOverview(this, at, dodInboxCurrent(this, at)),
        dodReportOverview(this, at), refreshing,
    )

    private fun sensor(id: String, state: String, configured: Boolean?) = MobileDodSensor(
        id, state, null, null, null, null,
        MobileDodSensorDetail(
            family = null, capability = null, configured = configured, provenance = null,
            lastPollUnix = null, dropped = null, history = null,
        ),
    )

    private fun finding(id: String, severity: String, observed: Long = now, sequence: ULong? = 1uL) = MobileDodFinding(
        id = id, rule = "rule", severity = severity, observedUnix = observed, summary = "observed",
        instance = "host", sequence = sequence, scopeObfuscated = false, basis = "inference",
        sensor = "cpu", recordDigest = null,
    )

    private fun question(severity: String, expires: Long = now + 100L) =
        MobileDodQuestion(MobileDodTicket("epoch", "one", "a".repeat(64), 1uL), severity, "cpu", null, null, now, expires)

    @Test
    fun onlyACompleteProofIsWorking() {
        val expected = DodOverallState(DodOverall.Working, R.string.dod_overview_reason_working)
        assertEquals(expected, dodOverallState(working, sensors, questions, reports))
        assertEquals(expected, snapshot.overall())
        // A kept page that is still proven needs no other sentence.
        assertEquals(expected, snapshot.overall(refreshing = true))
    }

    @Test
    fun nothingKnownIsNeverWorking() {
        val unknown = { reason: Int -> DodOverallState(DodOverall.NotKnown, reason) }
        assertEquals(
            unknown(R.string.dod_overview_reason_source_unknown), dodOverallState(emptyList(), sensors, questions, reports),
        )
        assertEquals(
            unknown(R.string.dod_overview_reason_sensors_unknown), dodOverallState(working, null, questions, reports),
        )
        assertEquals(
            unknown(R.string.dod_overview_reason_sensors_unproven),
            dodOverallState(working, sensors.copy(proven = false), questions, reports),
        )
        assertEquals(
            unknown(R.string.dod_overview_reason_questions_unknown), dodOverallState(working, sensors, null, reports),
        )
        assertEquals(
            unknown(R.string.dod_overview_reason_reports_unknown), dodOverallState(working, sensors, questions, null),
        )
        assertEquals(
            unknown(R.string.dod_overview_reason_refreshing), dodOverallState(working, sensors, null, reports, true),
        )
    }

    @Test
    fun redComesBeforeAmberAndAmberBeforeUnknown() {
        val urgentReport = reports.copy(urgent = 1)
        val urgentQuestion = DodQuestionOverview(1u, urgent = true)
        val failedSensor = DodSensorOverview(DodSensorCounts(1, 1, 0, 0), failed = 1, proven = false)
        val stopped = state(DodSourceKind.Stopped, DodRankAction)
        val red = listOf(
            R.string.dod_notice_stopped_title to dodOverallState(stopped, sensors, questions, reports),
            R.string.dod_overview_reason_report_urgent to dodOverallState(working, sensors, questions, urgentReport),
            R.string.dod_overview_reason_question_urgent to dodOverallState(working, sensors, urgentQuestion, reports),
            R.string.dod_overview_reason_sensor_failed to dodOverallState(working, failedSensor, questions, reports),
        )
        for ((reason, actual) in red) assertEquals(DodOverallState(DodOverall.ActNow, reason), actual)

        val late = state(DodSourceKind.Waiting, DodRankAttention)
        val notable = reports.copy(notable = 1)
        val open = DodQuestionOverview(1u, urgent = false)
        val retrying = DodSensorOverview(DodSensorCounts(1, 1, 0, 0), failed = 0, proven = false)
        val amber = listOf(
            R.string.dod_notice_waiting_title to dodOverallState(late, sensors, questions, reports),
            R.string.dod_overview_reason_report_notable to dodOverallState(working, sensors, questions, notable),
            R.string.dod_overview_reason_question to dodOverallState(working, sensors, open, reports),
            R.string.dod_overview_reason_sensor_look to dodOverallState(working, retrying, questions, reports),
        )
        for ((reason, actual) in amber) assertEquals(DodOverallState(DodOverall.WorthALook, reason), actual)

        assertEquals(DodOverall.ActNow, dodOverallState(late, retrying, open, urgentReport).overall)
        assertEquals(DodOverall.ActNow, dodOverallState(emptyList(), null, urgentQuestion, null).overall)
        assertEquals(DodOverall.WorthALook, dodOverallState(emptyList(), null, open, null).overall)
        assertEquals(DodOverall.WorthALook, dodOverallState(emptyList(), null, null, notable, true).overall)
    }

    @Test
    fun aStoppedCheckAsksForActionAndDismissingItChangesNothing() {
        val stopped = snapshot.copy(dispatcher = following.copy(state = "stopped", stop = "run_unsettled", sinceUnix = now - 50L))
        val expected = DodOverallState(DodOverall.ActNow, R.string.dod_notice_stopped_title)
        assertEquals(expected, stopped.overall())
        val states = dodSourceStates(stopped, now)
        assertTrue(DodDismissals().dismiss(states, now).hidesAll(states, now))
        assertEquals(expected, stopped.overall())
    }

    @Test
    fun theAgeOfAKeptPageIsNoNewWarning() {
        val stale = snapshot.copy(healthStale = true)
        assertEquals(DodOverallState(DodOverall.WorthALook, R.string.dod_notice_health_title), stale.overall())
        assertEquals(
            DodOverallState(DodOverall.NotKnown, R.string.dod_overview_reason_refreshing), stale.overall(refreshing = true),
        )
    }

    @Test
    fun aMissingInstallationSaysHowToSetItUp() {
        val missing = snapshot.copy(
            installed = false, source = "unverified", healthStale = null, healthWrittenUnix = null, inbox = null,
        )
        assertEquals(
            DodOverallState(DodOverall.NotKnown, R.string.dod_notice_setup_title, R.string.dod_notice_setup_advice),
            missing.overall(),
        )
    }

    @Test
    fun aClosedGapChangesNothing() {
        val gap = MobileDodDispatcherGap(now - 900L, "missing_rows", 0uL, null, now - 800L)
        assertEquals(DodOverall.Working, snapshot.copy(dispatcher = following.copy(gap = gap)).overall().overall)
        // On its own it proves nothing.
        val past = state(DodSourceKind.PastGap, DodRankNeutral)
        assertEquals(DodOverall.NotKnown, dodOverallState(past, sensors, questions, reports).overall)
    }

    @Test
    fun aSensorThatDoesNotExistHereNeverChangesTheSentence() {
        val value = snapshot.copy(
            sensors = listOf(bound, sensor("thermal", "not_present", null), sensor("gpu", "degraded", false)),
            expectedSensors = listOf("cpu", "thermal", "gpu"),
        )
        assertEquals(DodSensorOverview(DodSensorCounts(1, 0, 1, 1), 0, true), dodSensorOverview(value))
        assertEquals(DodOverall.Working, value.overall().overall)
    }

    @Test
    fun aMissingOrFailedExpectedSensorAsksForAction() {
        val missing = snapshot.copy(expectedSensors = listOf("cpu", "memory"))
        assertEquals(DodSensorCounts(1, 1, 0, 0), dodSensorOverview(missing)?.counts)
        assertEquals(1, dodSensorOverview(missing)?.failed)
        val failed = missing.copy(sensors = listOf(bound, sensor("memory", "degraded", true)))
        val expected = DodOverallState(DodOverall.ActNow, R.string.dod_overview_reason_sensor_failed)
        assertEquals(expected, missing.overall())
        assertEquals(expected, failed.overall())
        assertEquals(expected, missing.copy(sensors = emptyList()).overall())
        // Retrying is only amber.
        val retrying = missing.copy(sensors = listOf(bound, sensor("memory", "retrying", true)))
        assertEquals(DodOverallState(DodOverall.WorthALook, R.string.dod_overview_reason_sensor_look), retrying.overall())
    }

    @Test
    fun aSilentSensorIsNotProven() {
        for (value in listOf(
            snapshot.copy(expectedSensors = null), snapshot.copy(sensorsTruncated = true),
            snapshot.copy(sensors = listOf(bound.copy(readings = null))),
            snapshot.copy(sensors = listOf(bound.copy(errors = null))),
            snapshot.copy(sensors = listOf(sensor("cpu", "not_present", null))),
        )) {
            assertEquals(false, dodSensorOverview(value)?.proven)
            assertEquals(
                DodOverallState(DodOverall.NotKnown, R.string.dod_overview_reason_sensors_unproven), value.overall(),
            )
        }
        for (value in listOf(
            snapshot.copy(source = "unverified"), snapshot.copy(health = "missing"),
            snapshot.copy(healthStale = true), snapshot.copy(healthStale = null),
            snapshot.copy(sensors = emptyList(), expectedSensors = emptyList()),
            snapshot.copy(sensors = emptyList(), expectedSensors = null),
        )) assertNull(dodSensorOverview(value))
    }

    @Test
    fun noOpenQuestionDiffersFromAnUnknownNumber() {
        assertEquals(DodQuestionOverview(0u, false), dodQuestionOverview(snapshot, now, true))
        assertNull(dodQuestionOverview(snapshot, now, false))
        for (value in listOf(
            snapshot.copy(inbox = null), snapshot.copy(source = "unverified"),
            snapshot.copy(inbox = inbox.copy(questionGap = true)), snapshot.copy(inbox = inbox.copy(sourceCurrent = false)),
        )) assertNull(dodQuestionOverview(value, now, true))
        // A gap in the check is a state of its own and hides no question.
        assertEquals(
            DodQuestionOverview(2u, false),
            dodQuestionOverview(snapshot.copy(inbox = inbox.copy(coverageGap = true, pendingTotal = 2u)), now, true),
        )
        assertTrue(dodInboxCurrent(snapshot, now + 30L))
        assertFalse(dodInboxCurrent(snapshot, now + 31L))
        assertFalse(dodInboxCurrent(snapshot.copy(inbox = inbox.copy(asOfUnix = now - 31L)), now))
        assertFalse(dodInboxCurrent(snapshot.copy(inbox = null), now))
        assertEquals(R.string.dod_overview_reason_questions_unknown, snapshot.overall(at = now + 31L).reason)
    }

    @Test
    fun onlyAnUrgentQuestionThatIsStillOpenIsUrgent() {
        fun urgent(vararg rows: MobileDodQuestion) = dodQuestionOverview(
            snapshot.copy(inbox = inbox.copy(pendingTotal = 1u, questions = rows.toList())), now, true,
        )?.urgent
        assertEquals(true, urgent(question("high")))
        assertEquals(true, urgent(question("medium"), question("critical")))
        assertEquals(false, urgent(question("medium")))
        assertEquals(false, urgent(question("high", expires = now)))
    }

    @Test
    fun onlyReportsOfThePastDayCount() {
        val old = now - 86_401L
        assertEquals(
            DodReportOverview(2, 1),
            dodReportOverview(snapshot.copy(findings = listOf(
                finding("a", "high"), finding("b", "critical", now - 86_400L), finding("c", "medium"),
                finding("d", "low"), finding("e", "high", old), finding("f", "medium", old),
            )), now),
        )
        assertEquals(DodReportOverview(0, 0), dodReportOverview(snapshot.copy(findings = listOf(finding("a", "high", old))), now))
    }

    @Test
    fun anEmptyOrCutPageIsOnlyAnAnswerWithAProof() {
        val none = DodReportOverview(0, 0)
        assertEquals(none, dodReportOverview(snapshot.copy(findingsState = "missing", verifiedEmpty = true), now))
        for (value in listOf(
            snapshot.copy(findingsState = "unreadable", findingsComplete = false),
            snapshot.copy(findingsState = "unreadable", findingsComplete = false, verifiedEmpty = true),
            snapshot.copy(findingsState = "missing", findingsComplete = false),
            snapshot.copy(source = "unverified"),
        )) assertNull(dodReportOverview(value, now))

        val cut = snapshot.copy(findingsComplete = false, findings = listOf(finding("a", "low")), findingsRetainedTotal = 30uL)
        assertNull(dodReportOverview(cut, now))
        assertEquals(R.string.dod_overview_reason_reports_unknown, cut.overall().reason)
        // The page reaches back further than a day, so it hides nothing recent.
        assertEquals(none, dodReportOverview(cut.copy(findings = cut.findings + finding("b", "high", now - 86_401L)), now))
        val counts = MobileDodSeverityCounts(
            critical = 0uL, high = 0uL, medium = 0uL, low = 30uL, info = 0uL, other = 0uL,
        )
        assertEquals(none, dodReportOverview(cut.copy(findingsRetainedSeverity = counts), now))
        assertNull(dodReportOverview(cut.copy(findingsRetainedSeverity = counts.copy(high = 1uL, low = 29uL)), now))
        // Counts that do not add up prove nothing.
        assertNull(dodReportOverview(cut.copy(findingsRetainedSeverity = counts.copy(low = 29uL)), now))
    }

    @Test
    fun theNewestThreeReportsComeFirst() {
        val rows = listOf(
            finding("old", "high", now - 50L, 9uL), finding("first", "low", now, 1uL),
            finding("unplaced", "low", now, null), finding("second", "low", now, 2uL),
        )
        assertEquals(listOf("second", "first", "unplaced"), dodNewestReports(snapshot.copy(findings = rows)).map { it.id })
        assertEquals(emptyList<MobileDodFinding>(), dodNewestReports(snapshot))
    }

    /** Strings by name, plural items by name and quantity. */
    private fun texts(folder: String): List<Pair<String, String>> {
        fun Element.elements() = (0 until childNodes.length).mapNotNull { childNodes.item(it) as? Element }
        return DocumentBuilderFactory.newInstance().newDocumentBuilder()
            .parse(File("src/main/res/$folder/dod_overview_page.xml")).documentElement.elements().flatMap { entry ->
                val name = entry.getAttribute("name")
                if (entry.tagName == "plurals") {
                    entry.elements().map { "$name:${it.getAttribute("quantity")}" to it.textContent }
                } else listOf(name to entry.textContent)
            }
    }

    @Test
    fun everyLanguageHasTheSameOverviewTexts() {
        val placeholder = Regex("""%[0-9]+[$][a-z]""")
        val internalWords = listOf(
            "journal", "dispatcher", "export", "snapshot", "verteiler", "distribuidor", "instantánea",
            "répartiteur", "instantané",
        )
        fun placeholders(text: String) = placeholder.findAll(text).map { it.value }.sorted().toList()
        val english = texts("values")
        val expected = english.toMap().mapValues { placeholders(it.value) }
        assertTrue("No texts found", english.isNotEmpty())
        assertEquals("A name is used twice", english.size, expected.size)
        for (folder in listOf("values", "values-de", "values-es", "values-fr")) {
            val entries = texts(folder)
            assertEquals(folder, english.map { it.first }.sorted(), entries.map { it.first }.sorted())
            for ((key, text) in entries) {
                assertTrue("$folder $key prefix", key.startsWith("dod_overview_"))
                assertTrue("$folder $key is blank", text.isNotBlank())
                assertEquals("$folder $key", expected[key], placeholders(text))
                assertTrue("$folder $key has a stray percent sign", '%' !in placeholder.replace(text, ""))
                for (word in internalWords) {
                    assertTrue("$folder $key contains $word", !text.contains(word, ignoreCase = true))
                }
            }
        }
    }
}
