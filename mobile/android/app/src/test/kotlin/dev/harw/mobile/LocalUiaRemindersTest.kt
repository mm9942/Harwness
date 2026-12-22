package dev.harw.mobile

import java.io.File
import javax.xml.parsers.DocumentBuilderFactory
import org.junit.Assert.*
import org.junit.Test
import org.w3c.dom.Element

class LocalUiaRemindersTest {
    private val profile = "a".repeat(64)
    private val otherProfile = "b".repeat(64)
    private val uia = "harwness.agent.phone-uia@1"
    private val now = 10_000L

    private fun id(n: Int) = n.toString(16).padStart(32, '0')
    private fun note(n: Int, at: Long?) = LocalUiaBookEntry(id(n), LocalUiaBookKind.Note, "secret text", 1L, at)
    private fun reminder(n: Int, at: Long, profile: String = this.profile, uia: String = this.uia, epoch: Long = 3L) =
        LocalUiaReminder(profile, uia, id(n), at, epoch)

    private class FakeBoard(jobs: Map<Int, LocalUiaReminder?> = emptyMap()) : LocalUiaReminderBoard {
        val jobs = jobs.toMutableMap()
        val cancelled = mutableListOf<Int>()
        val added = mutableListOf<Triple<Int, LocalUiaReminder, Long>>()
        var accepts = true

        override fun pending(): Map<Int, LocalUiaReminder?> = jobs.toMap()
        override fun schedule(jobId: Int, reminder: LocalUiaReminder, delayMs: Long): Boolean {
            assertTrue(jobId in LocalUiaReminderJobIds)
            if (!accepts) return false
            added += Triple(jobId, reminder, delayMs)
            jobs[jobId] = reminder
            return true
        }
        override fun cancel(jobId: Int) {
            assertTrue(jobId in LocalUiaReminderJobIds)
            cancelled += jobId
            jobs.remove(jobId)
        }
    }

    private fun reconcile(board: FakeBoard, vararg entries: LocalUiaBookEntry, otherEpoch: Long = 3L) =
        reconcileLocalUiaReminders(board, profile, uia, 3L, entries.toList(), now) {
            if (it == otherProfile) otherEpoch else error("the current profile uses the epoch of this opening")
        }

    @Test fun reconcileAddsMovesAndRemovesExactlyTheRightJobs() {
        val board = FakeBoard(mapOf(
            52000 to reminder(1, 20_000L),
            52001 to reminder(2, 21_000L),
            52002 to reminder(3, 22_000L),
        ))
        val roomOnly = reconcile(board, note(1, 20_000L), note(2, 30_000L), note(3, null), note(4, 25_000L))
        assertEquals(emptySet<String>(), roomOnly)
        assertEquals(listOf(52001, 52002), board.cancelled)
        assertEquals(
            listOf(Triple(52001, reminder(4, 25_000L), 15_000L), Triple(52002, reminder(2, 30_000L), 20_000L)),
            board.added,
        )
        board.cancelled.clear()
        board.added.clear()
        reconcile(board, note(1, 20_000L), note(2, 30_000L), note(3, null), note(4, 25_000L))
        assertTrue(board.cancelled.isEmpty() && board.added.isEmpty())
    }

    @Test fun reconcileLeavesOtherOwnersAndFreesStaleOrUnreadableJobs() {
        val otherUia = reminder(1, 20_000L, uia = "other@1")
        val foreign = reminder(1, 20_000L, profile = otherProfile)
        val board = FakeBoard(mapOf(
            52000 to otherUia,
            52001 to foreign,
            52002 to reminder(1, 20_000L, epoch = 2L),
            52003 to null,
            52004 to reminder(1, 20_000L, uia = "other@1", epoch = 2L),
            52005 to reminder(1, 20_000L, profile = otherProfile, epoch = 2L),
        ))
        reconcile(board)
        assertEquals(mapOf(52000 to otherUia, 52001 to foreign), board.jobs)
        assertTrue(board.added.isEmpty())
    }

    @Test fun aSecondJobOfTheSameReminderIsRemoved() {
        val board = FakeBoard(mapOf(52000 to reminder(1, 20_000L), 52001 to reminder(1, 20_000L)))
        reconcile(board, note(1, 20_000L))
        assertEquals(1, board.jobs.size)
        assertTrue(board.added.isEmpty())
    }

    @Test fun anOverdueReminderKeepsItsJobButNeverGetsANewOne() {
        val empty = FakeBoard()
        assertEquals(emptySet<String>(), reconcile(empty, note(1, now), note(2, 1L)))
        assertTrue(empty.added.isEmpty())
        val waiting = FakeBoard(mapOf(52000 to reminder(1, 9_000L)))
        reconcile(waiting, note(1, 9_000L))
        assertEquals(setOf(52000), waiting.jobs.keys)
        assertTrue(waiting.cancelled.isEmpty())
    }

    @Test fun aRemovedClearedOrMovedReminderHasEnded() {
        val before = listOf(note(1, 1L), note(2, 2L), note(3, 3L), note(4, 4L), note(5, null))
        val after = listOf(note(1, 1L), note(2, null), note(3, 30_000L), note(5, 5L), note(6, 6L))
        assertEquals(setOf(id(2), id(3), id(4)), endedLocalUiaReminders(before, after))
        assertEquals(emptySet<String>(), endedLocalUiaReminders(emptyList(), after))
        assertEquals(emptySet<String>(), endedLocalUiaReminders(before, before))
    }

    @Test fun aReminderWithoutAJobIsReported() {
        val full = FakeBoard(LocalUiaReminderJobIds.associateWith { reminder(it, 20_000L, uia = "other@1") })
        assertEquals(64, full.jobs.size)
        assertEquals(setOf(id(1)), reconcile(full, note(1, 20_000L), note(2, 1L)))
        assertTrue(full.cancelled.isEmpty())

        val refusing = FakeBoard().apply { accepts = false }
        assertEquals(setOf(id(1), id(2)), reconcile(refusing, note(1, 20_000L), note(2, 21_000L)))

        // A job with this UIA id could not be read back.
        val unreadable = FakeBoard()
        val result = reconcileLocalUiaReminders(unreadable, profile, "not a valid id", 3L, listOf(note(1, 20_000L)), now) { 3L }
        assertEquals(setOf(id(1)), result)
        assertTrue(unreadable.added.isEmpty())
    }

    private fun run(
        board: FakeBoard, reminder: LocalUiaReminder?, posted: MutableList<LocalUiaReminder>,
        now: Long = 20_000L, epoch: Long = 3L, exists: Boolean? = true,
    ) = runLocalUiaReminder(52000, reminder, board, { now }, { epoch }, { exists }, { posted += it })

    @Test fun aDueReminderIsPostedOnce() {
        val due = reminder(1, 20_000L)
        val board = FakeBoard(mapOf(52000 to due))
        val posted = mutableListOf<LocalUiaReminder>()
        assertEquals(LocalUiaReminderRun.Delivered, run(board, due, posted))
        assertEquals(listOf(due), posted)
        assertTrue(board.added.isEmpty())
    }

    @Test fun anEarlyRunWaitsForTheRemainingTime() {
        val due = reminder(1, 20_000L)
        val board = FakeBoard(mapOf(52000 to due))
        val posted = mutableListOf<LocalUiaReminder>()
        assertEquals(LocalUiaReminderRun.Rescheduled, run(board, due, posted, now = 12_500L))
        assertEquals(listOf(Triple(52000, due, 7_500L)), board.added)
        board.accepts = false
        assertEquals(LocalUiaReminderRun.Retry, run(board, due, posted, now = 12_500L))
        assertTrue(posted.isEmpty())
    }

    @Test fun staleDeletedCancelledOrChangedRemindersDeliverNothing() {
        val due = reminder(1, 20_000L)
        val posted = mutableListOf<LocalUiaReminder>()
        val pending = mapOf(52000 to due)
        assertEquals(LocalUiaReminderRun.Dropped, run(FakeBoard(pending), null, posted))
        assertEquals(LocalUiaReminderRun.Dropped, run(FakeBoard(pending), due, posted, epoch = 4L))
        assertEquals(LocalUiaReminderRun.Dropped, run(FakeBoard(pending), due, posted, exists = false))
        assertEquals(LocalUiaReminderRun.Dropped, run(FakeBoard(), due, posted))
        assertEquals(LocalUiaReminderRun.Dropped, run(FakeBoard(mapOf(52000 to reminder(1, 30_000L))), due, posted))
        assertEquals(LocalUiaReminderRun.Retry, run(FakeBoard(pending), due, posted, exists = null))
        assertTrue(posted.isEmpty())
    }

    @Test fun fieldsHoldOnlyReferencesAndRoundTrip() {
        val value = reminder(1, 20_000L)
        val job = localUiaReminderFields(value)
        assertEquals(setOf("profile", "uia", "entry", "due", "epoch"), job.keys)
        assertEquals(value, localUiaReminder { job[it] })
        val visit = localUiaReminderVisitFields(value)
        assertEquals(setOf("profile", "uia", "epoch"), visit.keys)
        assertEquals(LocalUiaReminderVisit(profile, uia, 3L), localUiaReminderVisit(OpenLocalUiaReminderAction) { visit[it] })
        // Everything a job or a notification carries comes from these references.
        assertEquals(setOf(profile, uia, id(1), "20000", "3"), job.values.toSet())
        assertTrue(job.values.containsAll(visit.values))
    }

    @Test fun malformedJobFieldsAreUnreadable() {
        val valid = localUiaReminderFields(reminder(1, 20_000L))
        fun read(key: String, value: String?) = localUiaReminder { if (it == key) value else valid[it] }
        for (entry in listOf(null, "", id(0), "A".repeat(32), "a".repeat(31), "a".repeat(33))) assertNull(read("entry", entry))
        for (due in listOf(null, "", "0", "-1", "+1", "007", "1.0", "9223372036854775808")) assertNull(read("due", due))
        for (epoch in listOf(null, "-1", "+1", "007")) assertNull(read("epoch", epoch))
        assertNotNull(read("epoch", "0"))
    }

    @Test fun malformedVisitsAreRefused() {
        val valid = localUiaReminderVisitFields(reminder(1, 20_000L))
        fun read(key: String, value: String?) =
            localUiaReminderVisit(OpenLocalUiaReminderAction) { if (it == key) value else valid[it] }
        assertNotNull(read("none", null))
        assertNull(localUiaReminderVisit(null) { valid[it] })
        assertNull(localUiaReminderVisit("android.intent.action.VIEW") { valid[it] })
        for (value in listOf(null, "", "a".repeat(63), "A".repeat(64))) assertNull(read("profile", value))
        for (value in listOf(null, "", "a".repeat(257), "a b", "ä")) assertNull(read("uia", value))
        assertNotNull(read("uia", "a".repeat(256)))
        for (value in listOf(null, "", "-1", "+1", "007")) assertNull(read("epoch", value))
    }

    @Test fun theNotificationTextIsFixedInEveryLanguage() {
        for (folder in listOf("values", "values-de", "values-es", "values-fr")) {
            val strings = DocumentBuilderFactory.newInstance().newDocumentBuilder()
                .parse(File("src/main/res/$folder/local_uia_book_strings.xml"))
                .getElementsByTagName("string")
            val text = (0 until strings.length).associate { index ->
                val entry = strings.item(index) as Element
                entry.getAttribute("name") to entry.textContent.trim()
            }
            for (key in listOf("local_uia_book_notice_title", "local_uia_book_notice_text")) {
                val value = text.getValue(key)
                assertTrue("$folder $key", value.isNotBlank() && '%' !in value)
            }
        }
    }
}
