package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNotEquals
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditState
import uniffi.harw_mobile_ffi.MobileDodDispatchEvent
import uniffi.harw_mobile_ffi.MobileDodFinding
import uniffi.harw_mobile_ffi.MobileDodHistoryCursor
import uniffi.harw_mobile_ffi.MobileDodHistoryPage
import uniffi.harw_mobile_ffi.MobileDodHistoryRequest
import uniffi.harw_mobile_ffi.MobileDodInbox
import uniffi.harw_mobile_ffi.MobileDodIncidentEntry
import uniffi.harw_mobile_ffi.MobileDodJournal
import uniffi.harw_mobile_ffi.MobileDodJournalCursor
import uniffi.harw_mobile_ffi.MobileDodOrigin
import uniffi.harw_mobile_ffi.MobileDodQuery
import uniffi.harw_mobile_ffi.MobileDodRead
import uniffi.harw_mobile_ffi.MobileDodSnapshot

class DodIncidentHistoryTest {
    private val inbox = MobileDodInbox(
        "epoch", true, false, 0uL, 0u, 0u, 0u, 100L, emptyList(), emptyList(), null, null, false, null, null, null,
        emptyList(),
    )
    private val snapshot = MobileDodSnapshot(
        100L, "system", true, "unknown", "readable", 99L, 1u, false, emptyList(), false, null, null,
        "readable", true, emptyList(), null, MobileDodDefenseAuditState.MISSING, null, null, null, inbox, false, null,
    )
    private val asked = query(DodSection.Incidents).withIncidentHistory(DodSection.Incidents, null)

    private fun query(section: DodSection, after: MobileDodJournalCursor? = null): MobileDodQuery =
        dodPageQuery(section, false, null, after, null, null)

    private fun before(position: String): MobileDodQuery =
        query(DodSection.Incidents).withIncidentHistory(DodSection.Incidents, MobileDodHistoryCursor(position))

    private fun event(
        sequence: Int, kind: String, finding: String?, incident: ULong? = null, job: ULong? = null, detail: String? = null,
        severity: String? = null,
    ) = MobileDodDispatchEvent(sequence.toULong(), 10L + sequence, kind, finding, job, null, incident, detail, severity)

    private fun log(rows: List<MobileDodDispatchEvent>, epoch: String = "epoch", gap: Boolean = false) = snapshot.copy(
        inbox = inbox.copy(
            ownerEpoch = epoch,
            journal = MobileDodJournal(rows.size.toUInt(), rows.size.toULong(), rows.size.toULong(), gap, false, rows),
        ),
    )

    private fun entry(id: Int, outcome: String? = "notice") = MobileDodIncidentEntry(
        "entry-$id", "single", null, "listener-new", "high", "summary", id.toLong(), id.toLong(), 1uL,
        listOf("finding-$id"), outcome, null,
    )

    private fun page(ids: Iterable<Int>, next: String? = null, total: ULong = 48uL, lost: Boolean = false) =
        MobileDodHistoryPage(ids.map { entry(it) }, next?.let { MobileDodHistoryCursor(it) }, lost, total, 1L, 0uL, true)

    private fun read(value: MobileDodSnapshot, supported: Boolean = true) =
        MobileDodRead(value, true, true, true, supported)

    private fun list(asked: MobileDodQuery, page: MobileDodHistoryPage): DodIncidentList =
        dodIncidentList(asked, read(snapshot.copy(history = page)))!!

    private fun finding(id: String, severity: String = "high", rule: String = "listener-new", observed: Long = 50L) =
        MobileDodFinding(id, rule, severity, observed, "summary of $id", "producer", 1uL, false, null, "sensor", null)

    @Test
    fun aNotifyOnlyServerShowsEveryStoredNoticeWithAndWithoutItsOwnHistory() {
        val notices = log((1..48).map { event(it, "notice", "finding-$it") })
        val old = dodIncidentList(asked, read(notices, supported = false))!!
        assertFalse(old.place.stored)
        assertEquals((48 downTo 1).map { "finding:finding-$it" }, old.rows.map { it.id })
        assertTrue(old.rows.all { it.kind == "single" && it.incidentId == null && it.outcome == "notice" })
        assertNull(old.total)
        assertNull(old.older)

        val newest = list(asked, page(48 downTo 17, next = "e1.17"))
        val oldest = list(before(newest.older!!.position), page(16 downTo 1))
        assertEquals(listOf(32, 16), listOf(newest.rows.size, oldest.rows.size))
        assertEquals((48 downTo 1).map { "entry-$it" }, (newest.rows + oldest.rows).map { it.id })
        assertTrue(newest.place.newest)
        assertFalse(oldest.place.newest)
        assertNull(oldest.older)
        assertEquals(48uL, oldest.total)
    }

    @Test
    fun aGroupIsOneEntryWithItsLaterRows() {
        val rows = dodJournalEntries(log(listOf(
            event(1, "grouped", "one", incident = 9uL),
            event(2, "grouped", "two", incident = 9uL),
            event(3, "notice", "alone"),
            event(4, "notice", "one", job = 5uL, detail = "triage-verdict"),
            event(5, "source-gap", null, detail = "cursor_gap"),
        )))
        assertEquals(listOf("group:epoch:9", "finding:alone"), rows.map { it.id })
        val group = rows.first()
        assertEquals("group", group.kind)
        assertEquals(9uL, group.incidentId)
        assertEquals(listOf("one", "two"), group.findings)
        assertEquals(2uL, group.reports)
        assertEquals(11L, group.firstUnix)
        assertEquals(14L, group.lastUnix)
        assertEquals("verdict", group.outcome)
    }

    @Test
    fun aFindingInTwoGroupsKeepsItsUnnumberedRowsOutOfBoth() {
        val rows = dodJournalEntries(log(listOf(
            event(1, "grouped", "both", incident = 1uL),
            event(2, "grouped", "both", incident = 2uL),
            event(3, "dropped", "both"),
        )))
        assertEquals(listOf("group:epoch:2", "group:epoch:1"), rows.map { it.id })
        assertTrue(rows.all { it.findings == listOf("both") && it.outcome == null })
        assertEquals(listOf(12L, 11L), rows.map { it.lastUnix })
    }

    @Test
    fun recordedOutcomesMatchTheServersOwnHistory() {
        fun outcome(kind: String, job: ULong? = null, detail: String? = null) =
            event(1, kind, "one", job = job, detail = detail).recordedOutcome()
        assertEquals("dropped", outcome("dropped"))
        assertEquals("starved", outcome("starved"))
        assertEquals("withdrawn", outcome("question-withdrawn"))
        assertEquals("answered", outcome("answer-saved"))
        assertEquals("notice", outcome("notice"))
        assertEquals("notice", outcome("notice", detail = "watch-mode"))
        assertNull(outcome("notice", detail = "normal-treatment-after-answer"))
        assertNull(outcome("notice", 1uL, "triage-running"))
        assertEquals("verdict", outcome("notice", 1uL, "triage-verdict"))
        assertEquals("verdict", outcome("notice", 1uL, "triage-verdict-recovered"))
        assertEquals("failed", outcome("notice", 1uL, "triage-timeout"))
        assertEquals("failed", outcome("notice", 1uL))
        for (kind in listOf("queued", "question-opened", "grouped", "merged", "unattributed", "source-gap", "future")) {
            assertNull(kind, outcome(kind))
        }
    }

    @Test
    fun onlyTheIncidentsPageAsksForTheHistory() {
        val cursor = MobileDodHistoryCursor("e1.17")
        for (section in DodSection.entries) {
            val plain = query(section)
            val history = plain.withIncidentHistory(section, cursor).history
            assertEquals(MobileDodHistoryRequest(cursor).takeIf { section == DodSection.Incidents }, history)
            assertNull(plain.history)
        }
        assertEquals(MobileDodHistoryRequest(null), asked.history)
    }

    @Test
    fun aReadThatDidNotAskIsPendingAndAServerWithoutHistoryFallsBackToItsLog() {
        val notices = log(listOf(event(1, "notice", "one")))
        val other = query(DodSection.Decisions)
        assertTrue(dodIncidentsPending(other, read(notices)))
        assertNull(dodIncidentList(other, read(notices)))
        assertFalse(dodIncidentsPending(asked, read(notices)))
        assertEquals(1, dodIncidentList(asked, read(notices))!!.rows.size)
        assertFalse(dodIncidentsPending(other, read(notices, supported = false)))
        assertEquals(1, dodIncidentList(other, read(notices, supported = false))!!.rows.size)
        assertNull(dodIncidentList(asked, read(snapshot)))
        assertNull(dodIncidentList(asked, read(snapshot.copy(inbox = null))))
    }

    @Test
    fun aLostCursorShowsTheNewestEntriesAsAnotherPlace() {
        val older = list(before("e1.17"), page(16 downTo 1))
        val lost = list(before("e1.17"), page(60 downTo 29, next = "e2.29", total = 60uL, lost = true))
        assertNotEquals(older.place, lost.place)
        assertTrue(lost.place.newest)
        assertEquals(lost, dodHeldIncidents(older, lost))
    }

    @Test
    fun pollingKeepsTheReadersPlaceAndOnlyAnnouncesNewEntries() {
        val first = list(asked, page(3 downTo 1, total = 3uL))
        assertEquals(first, dodHeldIncidents(null, first))
        val changed = page(3 downTo 2, total = 3uL)
        val refreshed = dodHeldIncidents(
            first, list(asked, changed.copy(rows = listOf(entry(2, "verdict"), entry(3)))),
        )!!
        // Entry 1 is gone from the answer and entry 2 moved. Neither moves what is on screen.
        assertEquals(listOf("entry-3", "entry-2", "entry-1"), refreshed.rows.map { it.id })
        assertEquals("verdict", refreshed.rows[1].outcome)
        assertFalse(refreshed.news)
        val news = dodHeldIncidents(refreshed, list(asked, page(4 downTo 2, next = "e1.2", total = 4uL)))!!
        assertEquals(refreshed.rows.map { it.id }, news.rows.map { it.id })
        assertTrue(news.news)
        assertEquals(3uL, news.total)
        assertNull(news.older)
        assertTrue(dodHeldIncidents(news, first)!!.news)
    }

    @Test
    fun anOlderPageAnnouncesOnlyAGrownTotal() {
        val older = list(before("e1.17"), page(16 downTo 1))
        assertFalse(dodHeldIncidents(older, list(before("e1.17"), page(17 downTo 2)))!!.news)
        assertTrue(dodHeldIncidents(older, list(before("e1.17"), page(16 downTo 1, total = 49uL)))!!.news)
        val after = query(DodSection.Incidents, MobileDodJournalCursor("epoch", 1uL))
        val held = dodIncidentList(after, read(log(listOf(event(2, "notice", "two"))), supported = false))!!
        val grown = log(listOf(event(2, "notice", "two"), event(3, "notice", "three")))
        assertFalse(dodHeldIncidents(held, dodIncidentList(after, read(grown, supported = false)))!!.news)
    }

    @Test
    fun anEmptyOrDifferentListIsReplaced() {
        val empty = list(asked, page(emptyList(), total = 0uL))
        val filled = list(asked, page(2 downTo 1, total = 2uL))
        assertEquals(filled, dodHeldIncidents(empty, filled))
        val older = list(before("e1.17"), page(16 downTo 1))
        assertEquals(older, dodHeldIncidents(filled, older))
        assertNull(dodHeldIncidents(filled, null))
    }

    @Test
    fun missingOrAmbiguousReportsStayUnknown() {
        val rows = log(listOf(event(1, "notice", "one", severity = "medium"), event(2, "notice", "two", severity = "low")))
        val origin = MobileDodOrigin(emptyList(), null, null)
        val loaded = rows.copy(findings = listOf(
            finding("one").copy(origin = origin), finding("two"), finding("two", severity = "critical"),
        ))
        val (two, one) = dodJournalEntries(loaded)
        assertEquals("listener-new", one.rule)
        assertEquals("high", one.severity)
        assertEquals("summary of one", one.summary)
        assertEquals(origin, one.origin)
        for (missing in listOf(two) + dodJournalEntries(rows) + dodJournalEntries(loaded.copy(findingsState = "unreadable")) +
            dodJournalEntries(loaded.copy(source = "unverified"))
        ) {
            assertNull(missing.rule)
            assertNull(missing.summary)
            assertNull(missing.origin)
            assertEquals(if (missing.findings == listOf("one")) "medium" else "low", missing.severity)
        }
    }

    @Test
    fun loadedReportsAreOrderedBySeverityThenByTime() {
        val loaded = snapshot.copy(findings = listOf(
            finding("info", "info"), finding("odd", "future"), finding("old", "high", observed = 10L),
            finding("new", "high", observed = 20L), finding("worst", "critical"), finding("foreign", "critical"),
        ))
        assertEquals(
            listOf("worst", "new", "old", "info", "odd"),
            dodEntryFindings(loaded, listOf("info", "odd", "old", "new", "worst")).map { it.id },
        )
    }

    @Test
    fun listsOfTwoServersAreNeverMerged() {
        val rows = listOf(event(1, "grouped", "one", incident = 1uL))
        val first = dodIncidentList(
            query(DodSection.Incidents, MobileDodJournalCursor("first", 0uL)), read(log(rows, "first"), supported = false),
        )!!
        val second = dodIncidentList(
            query(DodSection.Incidents, MobileDodJournalCursor("second", 0uL)), read(log(rows, "second"), supported = false),
        )!!
        assertNotEquals(first.place, second.place)
        assertNotEquals(first.rows.map { it.id }, second.rows.map { it.id })
        assertEquals(second, dodHeldIncidents(first, second))
    }
}
