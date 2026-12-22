package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileDodCursor
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditState
import uniffi.harw_mobile_ffi.MobileDodDispatchEvent
import uniffi.harw_mobile_ffi.MobileDodFeedPage
import uniffi.harw_mobile_ffi.MobileDodInbox
import uniffi.harw_mobile_ffi.MobileDodJournal
import uniffi.harw_mobile_ffi.MobileDodJournalCursor
import uniffi.harw_mobile_ffi.MobileDodProbeCounters
import uniffi.harw_mobile_ffi.MobileDodQuestion
import uniffi.harw_mobile_ffi.MobileDodSensor
import uniffi.harw_mobile_ffi.MobileDodSnapshot
import uniffi.harw_mobile_ffi.MobileDodTicket

class DodAlertNavigationTest {
    private val audit = DodDefenseAuditView(MobileDodDefenseAuditState.MISSING)
    private val row = MobileDodDispatchEvent(8uL, 10L, "starved", "one", null, null, null, "breaker", "high")
    private val journal = MobileDodJournal(8u, 8uL, 8uL, false, false, listOf(row))
    private val ticket = MobileDodTicket("epoch", "one", "a".repeat(64), 4uL)
    private val question = MobileDodQuestion(ticket, "high", "cpu", null, null, 10L, 14L)
    private val inbox = MobileDodInbox(
        "epoch", true, false, 0uL, 0u, 0u, 1u, 12L, listOf(question), emptyList(),
        journal, null, false, null, null, null, emptyList(),
    )
    private val sensor = MobileDodSensor("cpu", "degraded", null, 1uL, 1uL, "fixture")
    private val snapshot = MobileDodSnapshot(
        12L, "system", true, "unknown", "readable", 11L, 1u, false, listOf(sensor), false, null, null,
        "readable", true, emptyList(), null, MobileDodDefenseAuditState.MISSING, null,
        null, null, inbox, false, null, expectedSensors = listOf("cpu"),
    )

    @Test
    fun journalReplayRequiresTheSameEventFromTheCurrentOwner() {
        val target = dodDispatchDestination(inbox, setOf(DodJournalNotice.Starved), false)
        assertEquals(MobileDodJournalCursor("epoch", 7uL), target.after)
        assertEquals(row, target.row)
        val next = row.copy(sequence = 9uL, detail = "global-budget")
        val replay = journal.copy(headSequence = 9uL, nextSequence = 9uL, rows = listOf(row, next))
        assertTrue(target.availableAt(snapshot.copy(inbox = inbox.copy(journal = replay)), audit, 10L))
        for (invalid in listOf(
            inbox.copy(ownerEpoch = "different"), inbox.copy(sourceCurrent = false),
            inbox.copy(journal = journal.copy(gap = true)),
            inbox.copy(journal = journal.copy(rows = listOf(row.copy(detail = "different")))),
            inbox.copy(journal = journal.copy(rows = listOf(row, row))),
            inbox.copy(journal = journal.copy(rows = listOf(next))),
        )) assertFalse(target.availableAt(snapshot.copy(inbox = invalid), audit, 0L))
        assertFalse(target.availableAt(snapshot.copy(source = "unverified"), audit, 0L))
        assertFalse(target.availableAt(snapshot, audit, 30_001L))
    }

    @Test
    fun gapsAndAmbiguousDispatchOnlyReloadTheSection() {
        val notices = setOf(DodJournalNotice.SourceGap)
        val gap = row.copy(kind = "source-gap")
        val page = inbox.copy(journal = journal.copy(rows = listOf(gap)))
        assertEquals(gap, dodDispatchDestination(page, notices, false).row)
        assertNull(dodDispatchDestination(page, notices, true).row)
        assertNull(dodDispatchDestination(page, setOf(DodJournalNotice.Gap), false).row)
        assertNull(dodDispatchDestination(page, notices + DodJournalNotice.Starved, false).row)
        val many = inbox.copy(journal = journal.copy(rows = listOf(gap.copy(sequence = 7uL), gap)))
        assertNull(dodDispatchDestination(many, notices, false).after)
    }

    @Test
    fun coverageLinksRequireExactSensorEvidenceAndNeverGuessAmongSeveralFailures() {
        val target = dodCoverageDestination(snapshot, null, null)
        assertEquals("cpu", target.sensorId)
        assertTrue(target.availableAt(snapshot, audit, 0L))
        assertFalse(target.availableAt(snapshot.copy(healthWrittenUnix = 12L), audit, 0L))
        assertFalse(target.availableAt(snapshot.copy(healthStale = true), audit, 0L))
        assertFalse(target.availableAt(snapshot.copy(sensors = listOf(sensor.copy(state = "bound"))), audit, 0L))
        val missing = snapshot.copy(sensors = emptyList())
        val lost = dodCoverageDestination(missing, null, null)
        assertEquals("cpu", lost.sensorId)
        assertTrue(lost.availableAt(missing, audit, 0L))
        assertFalse(lost.availableAt(snapshot, audit, 0L))
        assertNull(dodCoverageDestination(snapshot.copy(expectedSensors = listOf("cpu", "fs")), null, null).target)
        assertNull(dodCoverageDestination(snapshot.copy(sensorsTruncated = true), null, null).target)
        assertNull(dodCoverageDestination(null, null, null).target)
    }

    @Test
    fun probeDropsAndHistoryGapsDoNotFocusAnUnrelatedSensor() {
        val probes = MobileDodProbeCounters(1uL, 10uL, 3uL, 0uL, 0uL)
        val changed = snapshot.copy(probes = probes)
        val loss = dodCoverageDestination(changed, null, 2uL)
        assertEquals(DodCoverageTarget.Drops(11L, 3uL), loss.target)
        assertTrue(loss.availableAt(changed, audit, 0L))
        assertFalse(loss.availableAt(changed.copy(probes = probes.copy(dropped = 4uL)), audit, 0L))
        val after = MobileDodCursor("old", 4uL)
        val gap = MobileDodFeedPage(true, false, MobileDodCursor("new", 1uL), emptyList())
        val target = dodCoverageDestination(changed.copy(feed = gap), after, 3uL)
        assertEquals(DodCoverageTarget.Gap(after, gap.next), target.target)
        assertTrue(target.availableAt(snapshot.copy(feed = gap), audit, 0L))
        assertFalse(target.availableAt(snapshot.copy(feed = gap.copy(gap = false)), audit, 0L))
    }

    @Test
    fun questionAndSummaryRecheckTimeSpentInTransitWithoutTrustingFindingId() {
        val target = DodAlertDestination.Question(ticket)
        assertTrue(target.availableAt(snapshot, audit, 1_999L))
        assertFalse(target.availableAt(snapshot, audit, 2_000L))
        val other = question.copy(ticket = ticket.copy(recordDigest = "b".repeat(64)))
        assertFalse(target.availableAt(snapshot.copy(inbox = inbox.copy(questions = listOf(other))), audit, 0L))
        assertFalse(target.availableAt(snapshot.copy(inbox = inbox.copy(questionGap = true)), audit, 0L))
        val summary = DodPendingPage(DodQuestionFrame("epoch", true, 2u, setOf(4uL)))
        val partial = snapshot.copy(inbox = inbox.copy(pendingTotal = 2u))
        assertTrue(summary.availableAt(partial, audit, 1_999L))
        assertFalse(summary.availableAt(partial, audit, 2_000L))
        assertFalse(summary.availableAt(snapshot, audit, 0L))
    }
}
