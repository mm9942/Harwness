package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertTrue
import org.junit.Assert.assertNull
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileDodAnswer
import uniffi.harw_mobile_ffi.MobileDodAssignedIncident
import uniffi.harw_mobile_ffi.MobileDodAssignmentAdvice
import uniffi.harw_mobile_ffi.MobileDodQuestion
import uniffi.harw_mobile_ffi.MobileDodAnswerReceipt
import uniffi.harw_mobile_ffi.MobileDodAnswerRequest
import uniffi.harw_mobile_ffi.MobileDodDefenseAction
import uniffi.harw_mobile_ffi.MobileDodDefenseAudit
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditRow
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditState
import uniffi.harw_mobile_ffi.MobileDodDefenseOutcome
import uniffi.harw_mobile_ffi.MobileDodDispatchEvent
import uniffi.harw_mobile_ffi.MobileDodDisposition
import uniffi.harw_mobile_ffi.MobileDodFinding
import uniffi.harw_mobile_ffi.MobileDodInbox
import uniffi.harw_mobile_ffi.MobileDodJournal
import uniffi.harw_mobile_ffi.MobileDodSnapshot
import uniffi.harw_mobile_ffi.MobileDodTicket
import uniffi.harw_mobile_ffi.MobileDodVerdict
import uniffi.harw_mobile_ffi.MobileDodVerdictPage

class DodIncidentTimelineTest {
    private val digest = "a".repeat(64)
    private val other = "b".repeat(64)
    private val finding = MobileDodFinding(
        "one", "rule", "high", 1, "summary", "producer", 1uL, false, null, "sensor", digest,
    )
    private val group = MobileDodDispatchEvent(2uL, 2, "grouped", "one", null, null, 9uL, null, "high")
    private val journal = MobileDodJournal(1u, 2uL, 3uL, false, false, listOf(group))
    private val request = MobileDodAnswerRequest(
        "answer", MobileDodTicket("epoch", "one", digest, 1uL), MobileDodAnswer.TREAT_NORMALLY,
    )
    private val answer = MobileDodAnswerReceipt(request, 3, MobileDodDisposition.TRIAGE_QUEUED)
    private val inbox = MobileDodInbox(
        "epoch", true, false, 0uL, 0u, 0u, 0u, 8, emptyList(),
        listOf(answer, answer.copy(request = request.copy(ticket = request.ticket.copy(ownerEpoch = "old")))),
        journal, null, false, null, null, null, emptyList(),
    )
    private val verdict = MobileDodVerdict(1uL, "one", "unknown", "low", null, "why", null, 4L, digest, other)
    private val verdicts = MobileDodVerdictPage(
        "readable", 2uL, listOf(verdict.copy(recordDigest = other), verdict), null, false,
    )
    private val row = MobileDodDefenseAuditRow(digest, 5L, MobileDodDefenseAction.FREEZE, MobileDodDefenseOutcome.DENIED)
    private val history = MobileDodDefenseAudit(6, false, listOf(row, row.copy(recordDigest = other)))
    private val snapshot = MobileDodSnapshot(
        8, "system", true, "unknown", "readable", 6, 1u, false, emptyList(), false, null, null,
        "readable", true, listOf(finding), verdicts, MobileDodDefenseAuditState.VERIFIED, history,
        null, null, inbox, false, null,
    )

    @Test
    fun onlyExactRecordsFromTheCurrentEpochAndVerifiedSourcesAreLinked() {
        val entries = dodIncidentTimeline(snapshot, 9uL, history)
        assertEquals(listOf(1L, 2L, 3L, 4L, 5L), entries.map { it.at })
        assertEquals(listOf(1L, 2L, 3L, 4L), dodIncidentTimeline(snapshot, 9uL, null).map { it.at })
        assertTrue(dodIncidentTimeline(snapshot.copy(source = "other"), 9uL, history).isEmpty())
        assertTrue(dodIncidentTimeline(snapshot.copy(inbox = inbox.copy(sourceCurrent = false)), 9uL, history).isEmpty())
        assertTrue(dodIncidentTimeline(snapshot, 8uL, history).isEmpty())
        assertTrue(dodIncidentTimeline(snapshot, null, history).isEmpty())
    }

    @Test
    fun duplicateProducerIdsOrConflictingMembershipNeverAttachUnrelatedAnswersOrOutcomes() {
        val foreign = group.copy(sequence = 3uL, incidentId = 10uL)
        val ambiguous = journal.copy(rows = listOf(group, foreign))
        for (page in listOf(
            snapshot.copy(inbox = inbox.copy(journal = ambiguous)),
            snapshot.copy(findings = listOf(finding, finding.copy(recordDigest = other))),
            snapshot.copy(findingsState = "unreadable"),
            snapshot.copy(findings = emptyList()),
        )) {
            assertEquals(listOf(2L), dodIncidentTimeline(page, 9uL, history).map { it.at })
        }
    }

    @Test
    fun assignmentNavigationRequiresTheSameLiveGrantAndOriginalQuestionEvenWithoutAnswerRights() {
        val ticket = request.ticket
        val row = MobileDodAssignedIncident(
            "one", digest, "rule", "instance", "Emily", other, 11uL, "producer", 1uL,
            1uL, 3uL, 12, MobileDodAssignmentAdvice.AWAITING_OWNER, ticket,
        )
        val question = MobileDodQuestion(ticket, "high", "sensor", null, null, 2, 11)
        val current = inbox.copy(questions = listOf(question), pendingTotal = 1u, answerScope = null)
        val page = snapshot.copy(assignments = listOf(row), inbox = current)
        assertEquals(ticket, page.assignedTicket(row, 2_999L))
        assertNull(page.assignedTicket(row, 3_000L))
        assertTrue(page.currentAssignment(row, 3_000L))
        assertTrue(!page.currentAssignment(row, 4_000L))
        for (invalid in listOf(
            page.copy(assignments = null),
            page.copy(assignments = listOf(row, row)),
            page.copy(assignments = listOf(row.copy(grantRevision = 4uL))),
            page.copy(assignments = listOf(row.copy(assignmentRevision = 2uL))),
            page.copy(assignments = listOf(row.copy(coordinatorEpoch = 12uL))),
            page.copy(assignments = listOf(row.copy(assistantInstance = "other"))),
            page.copy(assignments = listOf(row.copy(source = digest))),
            page.copy(source = "other"),
            page.copy(findings = listOf(finding, finding)),
            page.copy(findings = listOf(finding.copy(instance = "other"))),
            page.copy(findings = listOf(finding.copy(sequence = 2uL))),
            page.copy(findings = listOf(finding.copy(recordDigest = other))),
            page.copy(inbox = current.copy(coverageGap = true)),
            page.copy(inbox = current.copy(questionGap = true)),
            page.copy(healthStale = null),
            page.copy(healthWrittenUnix = null),
            page.copy(healthWrittenUnix = 9L),
            page.copy(inbox = current.copy(sourceCurrent = false)),
            page.copy(inbox = current.copy(ownerEpoch = "old")),
            page.copy(inbox = current.copy(questions = listOf(question, question))),
            page.copy(inbox = current.copy(questions = listOf(question.copy(ticket = ticket.copy(revision = 2uL))))),
        )) assertNull(invalid.assignedTicket(row, 1L))
        for (invalid in listOf(row.copy(ticket = null), row.copy(findingId = "other"), row.copy(recordDigest = other))) {
            assertNull(page.copy(assignments = listOf(invalid)).assignedTicket(invalid, 1L))
        }
    }
}
