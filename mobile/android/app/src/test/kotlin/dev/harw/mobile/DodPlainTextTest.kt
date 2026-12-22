package dev.harw.mobile

import java.io.File
import java.time.Instant
import java.time.ZoneId
import javax.xml.parsers.DocumentBuilderFactory
import org.junit.Assert.assertEquals
import org.junit.Assert.assertNotNull
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import org.w3c.dom.Element

class DodPlainTextTest {
    private val rules = listOf(
        "advisory-correlate", "baseline-deviation", "egress-flow", "exec-writable-path", "listener-new",
        "persistence-write", "sensor-degraded", "structure-drift", "spool-degraded", "dispatch-starved",
    )
    private val utc = ZoneId.of("UTC")
    private val midday = seconds("2026-01-10T12:00:00Z")
    private val afterMidnight = seconds("2026-01-10T00:30:00Z")

    private fun seconds(time: String): Long = Instant.parse(time).epochSecond

    private fun at(unix: Long, zone: ZoneId = utc) = Instant.ofEpochSecond(unix).atZone(zone)

    @Test
    fun everyKnownRuleHasItsOwnTitleAndMeaning() {
        for (rule in rules) {
            assertNotNull("$rule title", dodRuleTitle(rule))
            assertNotNull("$rule meaning", dodRuleMeaning(rule))
        }
        assertEquals(10, rules.map(::dodRuleTitle).toSet().size)
        assertEquals(10, rules.map(::dodRuleMeaning).toSet().size)
    }

    @Test
    fun unknownValuesAreNeverGuessed() {
        for (rule in listOf(null, "", "made-up-rule", "listener_new", "unknown")) {
            assertNull("$rule title", dodRuleTitle(rule))
            assertNull("$rule meaning", dodRuleMeaning(rule))
        }
        for (value in listOf(null, "", "made-up", "unknown")) {
            assertNull("$value outcome", dodOutcomeText(value))
            assertNull("$value reason", dodReasonText(value))
        }
    }

    @Test
    fun outcomesAndReasonsAreKnownInBothSpellings() {
        val outcomes = listOf(
            "notice", "queued", "question_opened", "question_withdrawn", "withdrawn", "dropped", "starved",
            "grouped", "merged", "answer_saved", "unattributed", "source_gap", "failed", "verdict",
        )
        val reasons = listOf(
            "state_not_durable", "run_unsettled", "source_refused", "missing_rows", "cursor_gap", "unreadable_line",
            "legacy_coverage", "legacy_terminal_coverage", "unrecorded", "unrecorded_gap", "no_permission",
            "process_ended", "not_reported", "several_sources", "withheld", "unverified_source", "other",
            "permanent", "retries_exhausted", "virtual_machine", "unsupported", "stale", "probe_degraded",
        )
        for (value in outcomes) {
            assertNotNull(value, dodOutcomeText(value))
            assertEquals(value, dodOutcomeText(value), dodOutcomeText(value.replace('_', '-')))
        }
        for (value in reasons) {
            assertNotNull(value, dodReasonText(value))
            assertEquals(value, dodReasonText(value), dodReasonText(value.replace('_', '-')))
        }
        assertEquals(dodOutcomeText("withdrawn"), dodOutcomeText("question-withdrawn"))
        assertEquals(dodReasonText("missing_rows"), dodReasonText("cursor-gap"))
        assertEquals(dodReasonText("legacy_coverage"), dodReasonText("legacy-terminal-coverage"))
        assertEquals(dodReasonText("unrecorded"), dodReasonText("unrecorded-gap"))
    }

    @Test
    fun theLastHourIsWordedAsAnAge() {
        assertEquals(DodWhen.Now, dodWhen(midday, midday, utc))
        assertEquals(DodWhen.Now, dodWhen(midday - 59, midday, utc))
        assertEquals(DodWhen.Minutes(1), dodWhen(midday - 60, midday, utc))
        assertEquals(DodWhen.Minutes(59), dodWhen(midday - 3599, midday, utc))
        assertEquals(DodWhen.Today(at(midday - 3600)), dodWhen(midday - 3600, midday, utc))
        // Also across midnight.
        assertEquals(DodWhen.Minutes(40), dodWhen(afterMidnight - 40 * 60, afterMidnight, utc))
    }

    @Test
    fun olderTimesUseTheCalendarOfTheZone() {
        val evening = afterMidnight - 80 * 60
        assertEquals(DodWhen.Yesterday(at(evening)), dodWhen(evening, afterMidnight, utc))
        val older = midday - 2 * 86_400
        assertEquals(DodWhen.On(at(older)), dodWhen(older, midday, utc))

        val berlin = ZoneId.of("Europe/Berlin")
        val late = seconds("2026-01-10T22:15:00Z")
        val now = seconds("2026-01-10T23:30:00Z")
        assertEquals(DodWhen.Today(at(late)), dodWhen(late, now, utc))
        assertEquals(DodWhen.Yesterday(at(late, berlin)), dodWhen(late, now, berlin))
    }

    @Test
    fun aClockThatIsAheadNeverGivesANegativeAge() {
        assertEquals(DodWhen.Now, dodWhen(midday + 60, midday, utc))
        assertEquals(DodWhen.Today(at(midday + 61)), dodWhen(midday + 61, midday, utc))
        assertEquals(DodWhen.On(at(midday + 86_400)), dodWhen(midday + 86_400, midday, utc))
    }

    @Test
    fun missingAndImpossibleTimesStayUnknown() {
        assertNull(dodWhen(null, midday, utc))
        assertNull(dodWhen(Long.MIN_VALUE, midday, utc))
        assertNull(dodWhen(Long.MAX_VALUE, midday, utc))
        assertNull(dodWhen(midday, Long.MAX_VALUE, utc))
    }

    private fun texts(folder: String): List<Pair<String, String>> {
        val nodes = DocumentBuilderFactory.newInstance().newDocumentBuilder()
            .parse(File("src/main/res/$folder/dod_look.xml")).documentElement.childNodes
        return (0 until nodes.length).mapNotNull { nodes.item(it) as? Element }
            .map { it.getAttribute("name") to it.textContent }
    }

    @Test
    fun everyLanguageHasTheSamePlainTexts() {
        val placeholder = Regex("""%[0-9]+[$][a-z]""")
        val internalWords = listOf(
            "journal", "dispatcher", "export", "snapshot", "verteiler", "distribuidor", "instantánea",
            "répartiteur", "instantané",
        )
        fun placeholders(text: String) = placeholder.findAll(text).map { it.value }.sorted().toList()
        val english = texts("values")
        val expected = english.toMap().mapValues { placeholders(it.value) }
        assertTrue("No texts found", english.isNotEmpty())
        for (folder in listOf("values", "values-de", "values-es", "values-fr")) {
            val entries = texts(folder)
            assertEquals(folder, english.map { it.first }.sorted(), entries.map { it.first }.sorted())
            for ((key, text) in entries) {
                assertTrue("$folder $key prefix", key.startsWith("dod_look_"))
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
