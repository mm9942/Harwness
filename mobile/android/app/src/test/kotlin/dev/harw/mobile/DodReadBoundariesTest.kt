package dev.harw.mobile

import org.junit.Assert.*
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileDodCursor
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditState
import uniffi.harw_mobile_ffi.MobileDodDispatcher
import uniffi.harw_mobile_ffi.MobileDodInbox
import uniffi.harw_mobile_ffi.MobileDodJournalCursor
import uniffi.harw_mobile_ffi.MobileDodQuestion
import uniffi.harw_mobile_ffi.MobileDodQuestionCursor
import uniffi.harw_mobile_ffi.MobileDodRead
import uniffi.harw_mobile_ffi.MobileDodSensor
import uniffi.harw_mobile_ffi.MobileDodSnapshot
import uniffi.harw_mobile_ffi.MobileDodTicket
import uniffi.harw_mobile_ffi.MobileDodVerdictCursor

class DodReadBoundariesTest {
    private val scope = DodAlertScope(DodSourceScope("profile", "phone"), 1, 10uL)
    private val ticket = MobileDodTicket("epoch", "one", "a".repeat(64), 4uL)
    private val inbox = MobileDodInbox(
        "epoch", true, false, 0uL, 0u, 0u, 1u, 12L, listOf(MobileDodQuestion(ticket, "high", "cpu", null, null, 10L, 14L)),
        emptyList(), null, null, false, null, null, null, emptyList(),
    )
    private val snapshot = MobileDodSnapshot(
        12L, "system", true, "unknown", "readable", 11L, 1u, false,
        listOf(MobileDodSensor("cpu", "bound", null, 1uL, 1uL, "fixture")), false, null, null,
        "readable", true, emptyList(), null, MobileDodDefenseAuditState.MISSING, null,
        null, null, inbox, false, null, expectedSensors = listOf("cpu"),
    )

    private fun query(section: DodSection) = dodPageQuery(section, false, null, null, null, null)

    // Always a given time: the default asks the phone's clock.
    private fun entry(section: DodSection, observedAt: Long = 1_000L, value: MobileDodSnapshot = snapshot) =
        DodPageRead(scope, query(section), DodReadResult.Ready(MobileDodRead(value, true, true, true), observedAt), observedAt)

    @Test fun aKeptPageIsNeverTheCurrentAnswer() {
        val page = entry(DodSection.Inbox)
        val kept = mapOf(DodSection.Inbox to page)
        val loading = dodShownRead(scope, scope, DodSection.Inbox, null, kept)!!
        assertSame(page, loading.page)
        assertFalse(loading.fresh)
        assertNull(loading.current)
        val answered = dodShownRead(scope, scope, DodSection.Inbox, page.ready, kept)!!
        assertTrue(answered.fresh)
        assertSame(page.ready, answered.current)
        // Equal content from another read is still another read.
        assertNull(dodShownRead(scope, scope, DodSection.Inbox, page.ready.copy(), kept))
        assertNull(dodShownRead(scope, scope, DodSection.Inbox, page.ready, emptyMap()))
    }

    @Test fun anotherScopeOrARefusedReadShowsNoKeptPage() {
        val page = entry(DodSection.Inbox)
        val kept = mapOf(DodSection.Inbox to page)
        for (other in listOf(
            scope.copy(link = 11uL), scope.copy(generation = 2), scope.copy(source = DodSourceScope("second", "phone")), null,
        )) for (read in listOf(null, page.ready)) {
            assertNull(dodShownRead(other, other, DodSection.Inbox, read, kept))
            assertNull(dodShownRead(scope, other, DodSection.Inbox, read, kept))
            assertNull(dodShownRead(other, scope, DodSection.Inbox, read, kept))
        }
        for (read in listOf(DodReadResult.Unavailable, DodReadResult.Unsupported, DodReadResult.Busy)) {
            assertNull(dodShownRead(scope, scope, DodSection.Inbox, read, kept))
        }
    }

    @Test fun aTabChangeShowsOnlyAReadThatAskedForWhatTheTabNeeds() {
        val sensors = entry(DodSection.Sensors, 9_000L)
        for (section in listOf(DodSection.Overview, DodSection.Incidents, DodSection.Decisions, DodSection.Inbox)) {
            assertFalse(sensors.query.covers(section))
            assertNull(dodShownRead(scope, scope, section, null, mapOf(DodSection.Sensors to sensors)))
        }
        val overview = entry(DodSection.Overview, 2_000L)
        for (section in listOf(DodSection.Sensors, DodSection.Findings, DodSection.Inbox)) {
            assertTrue(overview.query.covers(section))
        }
        assertFalse(overview.query.covers(DodSection.Decisions))
        val decisions = entry(DodSection.Decisions, 5_000L)
        val kept = mapOf(DodSection.Sensors to sensors, DodSection.Overview to overview, DodSection.Decisions to decisions)
        assertSame(overview, dodShownRead(scope, scope, DodSection.Overview, null, kept)!!.page)
        assertSame(decisions, dodShownRead(scope, scope, DodSection.Inbox, null, kept)!!.page)
        assertSame(sensors, dodShownRead(scope, scope, DodSection.Findings, null, kept)!!.page)
    }

    @Test fun aStoppedDispatcherWithoutInboxIsAValidAnswer() {
        val stopped = snapshot.copy(
            inbox = null, dispatcher = MobileDodDispatcher("stopped", 10L, "state_not_durable", null, 0uL, 0uL),
        )
        val page = entry(DodSection.Inbox, value = stopped)
        val shown = dodShownRead(scope, scope, DodSection.Inbox, page.ready, mapOf(DodSection.Inbox to page))!!
        assertTrue(shown.fresh)
        assertNotNull(shown.current)
        assertTrue(page.query.covers(DodSection.Inbox))
        assertTrue(stopped.dispatcherStopped())
        assertFalse(snapshot.copy(dispatcher = null).dispatcherStopped())
        assertFalse(stopped.copy(dispatcher = stopped.dispatcher!!.copy(state = "waiting")).dispatcherStopped())
    }

    @Test fun anAlertOpensOnlyOnAMatchingCurrentRead() {
        val audit = DodDefenseAuditView(MobileDodDefenseAuditState.MISSING)
        val page = entry(DodSection.Inbox)
        val target = DodAlertDestination.Question(ticket)
        assertTrue(target.opensOn(DodShownRead(page, fresh = true), snapshot, audit, 1_500L))
        assertFalse(target.opensOn(DodShownRead(page, fresh = false), snapshot, audit, 1_500L))
        assertFalse(target.opensOn(null, snapshot, audit, 1_500L))
        assertFalse(target.opensOn(DodShownRead(page, fresh = true), null, audit, 1_500L))
        val revised = DodAlertDestination.Question(ticket.copy(revision = 5uL))
        assertFalse(revised.opensOn(DodShownRead(page, fresh = true), snapshot, audit, 1_500L))
        assertFalse(target.opensOn(DodShownRead(page, fresh = true), snapshot, audit, 1_000L + 30_001L))
    }

    @Test fun everyPageAsksOnlyForItsOwnParts() {
        val finding = MobileDodCursor("export", 3uL)
        val journal = MobileDodJournalCursor("epoch", 5uL)
        val question = MobileDodQuestionCursor("epoch", 6uL)
        val verdict = MobileDodVerdictCursor(7uL, "b".repeat(64))
        for (section in DodSection.entries) {
            val asked = dodPageQuery(section, true, finding, journal, question, verdict)
            val verdicts = section == DodSection.Decisions || section == DodSection.Incidents
            assertEquals(verdicts, asked.includeVerdicts)
            assertEquals(section != DodSection.Sensors && section != DodSection.Findings, asked.includeInbox)
            assertEquals(finding.takeIf { section == DodSection.Findings }, asked.feed?.after)
            assertEquals(journal.takeIf { verdicts }, asked.journalAfter)
            assertEquals(question.takeIf { section == DodSection.Inbox }, asked.questionAfter)
            assertEquals(verdict.takeIf { section == DodSection.Decisions }, asked.verdictBefore)
            assertNull(asked.history)
            assertTrue(asked.covers(section))
        }
        assertNotNull(dodPageQuery(DodSection.Findings, true, null, null, null, null).feed)
        assertNull(dodPageQuery(DodSection.Findings, false, finding, null, null, null).feed)
    }

    @Test fun delayedResultCannotEnterAnotherPageVisitOrSource() {
        val first = DodReadFence("source-a")
        assertTrue(first.accepts(first, "source-a", true))
        assertFalse(first.accepts(DodReadFence("source-a"), "source-a", true))
        assertFalse(first.accepts(first, "source-b", true))
        assertFalse(first.accepts(first, "source-a", false))
    }

    @Test fun historyContinuationRequiresProgressAndStopsAtABoundedEnd() {
        val old = DodHistoryCursor("export-a", 4uL)
        val next = DodHistoryCursor("export-a", 6uL)
        assertEquals(next, dodHistoryContinuation(old, next, true, 2))
        assertNull(dodHistoryContinuation(old, old, true, 2))
        assertNull(dodHistoryContinuation(next, old, true, 2))
        assertNull(dodHistoryContinuation(old, next, true, 0))
        assertNull(dodHistoryContinuation(old, next, false, 2))
        assertEquals(DodHistoryCursor("new-export", 1uL),
            dodHistoryContinuation(old, DodHistoryCursor("new-export", 1uL), true, 1))
    }

    @Test fun differentRecipientAndReopenedOccurrenceDoNotEraseAnUnresolvedFence() {
        val records = listOf(
            DodPendingRecord("source-a", "actor-a", "request-a", "occurrence-a", "payload-a"),
            DodPendingRecord("source-a", "actor-b", "request-b", "occurrence-a", "payload-b"),
            DodPendingRecord("source-b", "actor-a", "request-c", "occurrence-a", "payload-c"),
        )
        assertEquals(listOf("request-a"), dodPendingFor(records, "source-a", "actor-a").map { it.requestId })
        assertFalse(dodAnswerAdmissible(records, "source-a", "actor-a", "occurrence-a", "another-request"))
        assertFalse(dodAnswerAdmissible(records, "source-a", "actor-a", "next-revision", "request-a"))
        assertTrue(dodAnswerAdmissible(records, "source-a", "actor-a", "next-revision", "another-request"))
        assertTrue(dodAnswerAdmissible(records, "source-a", "actor-c", "occurrence-a", "another-request"))
    }
}
