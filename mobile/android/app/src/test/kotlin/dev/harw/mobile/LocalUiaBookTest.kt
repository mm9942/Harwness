package dev.harw.mobile

import java.time.Instant
import java.time.ZoneId
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import org.junit.Assert.*
import org.junit.Test

class LocalUiaBookTest {
    private fun id(n: Int) = n.toString(16).padStart(32, '0')
    private fun memory(n: Int, text: String) = LocalUiaBookEntry(id(n), LocalUiaBookKind.Memory, text, n.toLong(), null)
    private fun note(n: Int, text: String, at: Long? = null) =
        LocalUiaBookEntry(id(n), LocalUiaBookKind.Note, text, n.toLong(), at)

    private class Write(val revision: Long, val entries: List<LocalUiaBookEntry>)
    private class Failure(val issue: LocalUiaBookIssue, val answer: suspend (Write) -> LocalUiaBookResult)

    /** Compare-and-swap like the encrypted book, plus scripted answers. */
    private class FakePort(var revision: Long, var entries: List<LocalUiaBookEntry>) : LocalUiaBookPort {
        val writes = mutableListOf<Write>()
        var reads = 0
        var readAnswer: (() -> LocalUiaBookResult)? = null
        var writeAnswer: (suspend (Write) -> LocalUiaBookResult)? = null

        fun commit(next: List<LocalUiaBookEntry>): LocalUiaBookResult {
            revision += 1
            entries = next
            return LocalUiaBookResult.Book(revision, entries)
        }

        override suspend fun read(): LocalUiaBookResult {
            reads += 1
            return readAnswer?.invoke() ?: LocalUiaBookResult.Book(revision, entries)
        }

        override suspend fun replace(expectedRevision: Long, entries: List<LocalUiaBookEntry>): LocalUiaBookResult {
            val write = Write(expectedRevision, entries)
            writes += write
            writeAnswer?.let { return it(write) }
            return if (expectedRevision == revision) commit(entries) else LocalUiaBookResult.Changed
        }
    }

    private val scheduled = mutableListOf<List<LocalUiaBookEntry>>()
    private var nextId = 100

    private fun editor(port: FakePort, roomOnly: Set<String> = emptySet()) = LocalUiaBookEditor(
        port = { port }, newId = { id(nextId++) }, clock = { 1_000L },
        onBook = { entries ->
            scheduled += entries
            roomOnly
        },
    )

    private val start = listOf(memory(1, "one"), note(2, "two", 5_000L), memory(3, "three"))

    @Test fun reviewedExcerptsAppendOnceToTheSameBookWithoutTouchingNotesOrReminders() = runBlocking {
        val port = FakePort(7L, start)
        val editor = editor(port)
        editor.load()
        val seen = requireNotNull(editor.view.value.book)
        assertFalse(editor.addReviewed(seen, port, emptyList()))
        assertFalse(editor.addReviewed(seen, port, listOf("ONE!")))
        assertFalse(editor.addReviewed(seen, port, listOf("Tea", "TEA.")))
        assertFalse(editor.addReviewed(seen, FakePort(7L, start), listOf("Tea")))
        assertTrue(port.writes.isEmpty())
        assertTrue(editor.addReviewed(seen, port, listOf("I prefer tea.", "I speak German.")))
        assertFalse(editor.addReviewed(seen, port, listOf("I read in English.")))
        assertEquals(7L, port.writes.single().revision)
        assertEquals(start, port.entries.take(3))
        assertEquals(listOf("I prefer tea.", "I speak German."), port.entries.drop(3).map { it.text })
        assertTrue(port.entries.drop(3).all { it.kind == LocalUiaBookKind.Memory && it.remindAtMs == null })
        assertEquals(port.entries, scheduled.last())
    }

    @Test fun lostReviewReplyIsConfirmedOnlyByReadingBackTheExactNewEntries() = runBlocking {
        for (committed in listOf(true, false)) {
            val port = FakePort(7L, start)
            val editor = editor(port)
            editor.load()
            val seen = requireNotNull(editor.view.value.book)
            port.writeAnswer = { write ->
                // Another window might have added the same text under a different id.
                port.commit(if (committed) write.entries else start + memory(9, "I prefer tea."))
                LocalUiaBookResult.Unavailable
            }
            assertEquals(committed, editor.addReviewed(seen, port, listOf("I prefer tea.")))
            assertEquals(2, port.reads)
            assertEquals(port.entries, editor.view.value.entries)
            assertFalse(editor.addReviewed(seen, port, listOf("I prefer tea.")))
            assertEquals(1, port.writes.size)
        }
    }

    @Test fun unavailableReviewReadbackBlocksAnyResubmission() = runBlocking {
        val port = FakePort(7L, start)
        val editor = editor(port)
        editor.load()
        val seen = requireNotNull(editor.view.value.book)
        port.writeAnswer = { LocalUiaBookResult.Unavailable }
        port.readAnswer = { LocalUiaBookResult.Locked }
        assertFalse(editor.addReviewed(seen, port, listOf("I prefer tea.")))
        assertTrue(editor.view.value.needsRead)
        assertFalse(editor.addReviewed(seen, port, listOf("I prefer tea.")))
        assertEquals(2, port.reads)
        assertEquals(1, port.writes.size)
    }

    @Test fun reviewedMemoryRejectsOverflowAndNeverRetriesARevisionConflict() = runBlocking {
        val port = FakePort(1L, start)
        val editor = editor(port)
        editor.load()
        val seen = requireNotNull(editor.view.value.book)
        assertFalse(editor.addReviewed(seen, port, listOf("ä".repeat(2048), "a".repeat(4096))))
        assertEquals(LocalUiaBookIssue.Limit, editor.view.value.issue)
        assertTrue(port.writes.isEmpty())
        port.commit(start + memory(9, "another change"))
        assertFalse(editor.addReviewed(seen, port, listOf("I prefer coffee.")))
        assertEquals(LocalUiaBookIssue.Changed, editor.view.value.issue)
        assertEquals(1, port.writes.size)
        assertEquals(port.entries, editor.view.value.entries)
        assertEquals("another change", port.entries.last().text)
    }

    @Test fun addEditAndDeleteKeepTheOtherEntriesAndPassTheReadRevision() = runBlocking {
        val port = FakePort(7L, start)
        val editor = editor(port, roomOnly = setOf(id(2)))
        editor.load()
        assertEquals(start, editor.view.value.entries)

        editor.begin(LocalUiaBookKind.Note)
        editor.type("  new  ")
        editor.remind(9_000L)
        editor.save()
        val added = LocalUiaBookEntry(id(100), LocalUiaBookKind.Note, "new", 1_000L, 9_000L)
        assertEquals(7L, port.writes.last().revision)
        assertEquals(start + added, port.writes.last().entries)
        assertNull(editor.view.value.draft)
        assertNull(editor.view.value.issue)
        assertFalse(editor.view.value.busy)

        editor.edit(start[1])
        editor.type("changed")
        editor.save()
        assertEquals(8L, port.writes.last().revision)
        assertEquals(listOf(start[0], note(2, "changed", 5_000L), start[2], added), port.writes.last().entries)

        assertTrue(editor.delete(id(1)))
        assertEquals(9L, port.writes.last().revision)
        assertEquals(listOf(note(2, "changed", 5_000L), start[2], added), port.writes.last().entries)
        assertFalse(editor.delete(id(1)))
        assertEquals(3, port.writes.size)
        // One read and three writes, each followed by a reconcile of what is saved.
        assertEquals(4, scheduled.size)
        assertEquals(port.entries, scheduled.last())
        assertEquals(setOf(id(2)), editor.view.value.roomOnly)
    }

    @Test fun changedShowsTheFreshBookAndNeverWritesTwice() = runBlocking {
        val port = FakePort(1L, start)
        val editor = editor(port)
        editor.load()
        editor.edit(start[0])
        editor.type("mine")
        port.commit(listOf(memory(1, "theirs"), start[2]))

        editor.save()
        assertEquals(1, port.writes.size)
        assertEquals(2, port.reads)
        val view = editor.view.value
        assertEquals(LocalUiaBookIssue.Changed, view.issue)
        assertEquals(listOf(memory(1, "theirs"), start[2]), view.entries)
        assertEquals("mine", view.draft?.text)
        assertFalse(view.needsRead)

        editor.save()
        assertEquals(2, port.writes.size)
        assertEquals(2L, port.writes.last().revision)
        assertEquals(listOf(memory(1, "mine"), start[2]), port.entries)
        assertNull(editor.view.value.draft)
    }

    @Test fun aConflictStaysVisibleUntilTheDraftIsClosed() = runBlocking {
        val port = FakePort(1L, start)
        val editor = editor(port)
        editor.load()
        editor.edit(start[0])
        editor.type("mine")
        assertFalse(editor.view.value.conflict)
        port.commit(listOf(memory(1, "theirs"), start[2]))
        editor.save()
        assertTrue(editor.view.value.conflict)

        editor.type("a".repeat(4097))
        editor.save()
        assertEquals(LocalUiaBookIssue.Limit, editor.view.value.issue)
        assertTrue(editor.view.value.conflict)
        editor.type("mine again")
        assertNull(editor.view.value.issue)
        assertTrue(editor.view.value.conflict)
        port.writeAnswer = { LocalUiaBookResult.Unavailable }
        editor.save()
        editor.load()
        assertNull(editor.view.value.issue)
        assertTrue(editor.view.value.conflict)

        editor.discard()
        assertFalse(editor.view.value.conflict)
        port.writeAnswer = null
        port.commit(port.entries)
        assertFalse(editor.delete(id(1)))
        assertEquals(LocalUiaBookIssue.Changed, editor.view.value.issue)
        assertFalse(editor.view.value.conflict)

        editor.edit(editor.view.value.entries[0])
        editor.type("mine")
        port.commit(port.entries)
        editor.save()
        assertTrue(editor.view.value.conflict)
        editor.save()
        assertNull(editor.view.value.draft)
        assertFalse(editor.view.value.conflict)
    }

    @Test fun changedKeepsTheDraftOfAnEntryDeletedMeanwhileAndAddsItOnlyOnRequest() = runBlocking {
        val port = FakePort(1L, start)
        val editor = editor(port)
        editor.load()
        editor.edit(start[0])
        editor.type("mine")
        port.commit(start.drop(1))
        editor.save()
        assertEquals(start.drop(1), port.entries)
        assertNotNull(editor.view.value.draft)
        editor.save()
        assertEquals(start.drop(1) + memory(1, "mine"), port.entries)
    }

    @Test fun changedFollowedByAFailedReadBlocksWritingUntilTheNextRead() = runBlocking {
        val port = FakePort(1L, start)
        val editor = editor(port)
        editor.load()
        editor.edit(start[0])
        editor.type("mine")
        port.commit(start.drop(1))
        port.readAnswer = { LocalUiaBookResult.Unavailable }
        editor.save()
        assertTrue(editor.view.value.needsRead)
        editor.save()
        assertEquals(1, port.writes.size)

        port.readAnswer = null
        editor.load()
        assertFalse(editor.view.value.needsRead)
        assertEquals(LocalUiaBookIssue.Changed, editor.view.value.issue)
        assertEquals("mine", editor.view.value.draft?.text)
        assertEquals(1, port.writes.size)
    }

    @Test fun changedDeleteAndDoneOnlyShowTheFreshList() = runBlocking {
        val port = FakePort(1L, start)
        val editor = editor(port)
        editor.load()
        port.commit(start + memory(4, "four"))
        assertFalse(editor.delete(id(1)))
        assertEquals(LocalUiaBookIssue.Changed, editor.view.value.issue)
        assertEquals(4, editor.view.value.entries.size)
        port.commit(port.entries)
        assertFalse(editor.done(id(2), 5_000L))
        assertEquals(2, port.writes.size)
        assertEquals(4, port.entries.size)
    }

    @Test fun localLimitsKeepTheTextWithoutAWrite() = runBlocking {
        val port = FakePort(1L, listOf(memory(1, "a".repeat(4096)), memory(2, "b".repeat(4000))))
        val editor = editor(port)
        editor.load()
        for (text in listOf("c".repeat(4097), "c".repeat(97), "   ", "\uD83D")) {
            editor.begin(LocalUiaBookKind.Memory, text)
            editor.save()
            assertEquals(LocalUiaBookIssue.Limit, editor.view.value.issue)
            assertEquals(text, editor.view.value.draft?.text)
            assertFalse(editor.view.value.needsRead)
            editor.discard()
            assertNull(editor.view.value.issue)
        }
        assertTrue(port.writes.isEmpty())
        editor.begin(LocalUiaBookKind.Memory, "c".repeat(96))
        editor.save()
        assertEquals(1, port.writes.size)
    }

    @Test fun fitsMatchesEveryLimitOfTheEncryptedBook() {
        fun notes(count: Int, text: String = "x", at: Long? = null) = (1..count).map { note(it, text, at) }
        assertTrue(localUiaBookFits(emptyList()))
        assertTrue(localUiaBookFits(notes(128)))
        assertFalse(localUiaBookFits(notes(129)))
        assertTrue(localUiaBookFits(notes(64, at = 1L)))
        assertFalse(localUiaBookFits(notes(65, at = 1L)))
        assertFalse(localUiaBookFits(notes(1, at = 0L)))
        assertFalse(localUiaBookFits(listOf(LocalUiaBookEntry(id(1), LocalUiaBookKind.Memory, "x", 1L, 5L))))
        assertFalse(localUiaBookFits(listOf(memory(1, "x"), note(1, "y"))))
        assertFalse(localUiaBookFits(listOf(note(0, "x"))))
        // 14 + 15 * (35 + 4096) = 61979, which leaves 3557 bytes for the last entry.
        val large = notes(15, "x".repeat(4096))
        assertTrue(localUiaBookFits(large + note(16, "x".repeat(3522))))
        assertFalse(localUiaBookFits(large + note(16, "x".repeat(3523))))
    }

    @Test fun everyFailureKeepsTheTypedText() = runBlocking {
        val failures = listOf(
            Failure(LocalUiaBookIssue.Limit) { LocalUiaBookResult.Limit },
            Failure(LocalUiaBookIssue.Locked) { LocalUiaBookResult.Locked },
            Failure(LocalUiaBookIssue.Unavailable) { LocalUiaBookResult.Unavailable },
            Failure(LocalUiaBookIssue.Unavailable) { throw IllegalStateException("fixture") },
            Failure(LocalUiaBookIssue.Unavailable) { throw UnsatisfiedLinkError("fixture") },
        )
        for (failure in failures) {
            val port = FakePort(1L, start)
            port.writeAnswer = failure.answer
            val editor = editor(port)
            editor.load()
            editor.begin(LocalUiaBookKind.Note, "typed")
            editor.save()
            val view = editor.view.value
            assertEquals(failure.issue, view.issue)
            assertEquals("typed", view.draft?.text)
            assertEquals(failure.issue != LocalUiaBookIssue.Limit, view.needsRead)
            assertFalse(view.busy)
            assertEquals(1, port.writes.size)
            assertEquals(1, port.reads)
        }
    }

    @Test fun anUnknownOutcomeIsReadBeforeAnythingIsWrittenAgain() = runBlocking {
        val port = FakePort(1L, start)
        port.writeAnswer = {
            port.commit(it.entries)
            LocalUiaBookResult.Unavailable
        }
        val editor = editor(port)
        editor.load()
        editor.begin(LocalUiaBookKind.Note, " typed ")
        editor.save()
        editor.save()
        assertFalse(editor.done(id(2), 5_000L))
        assertEquals(1, port.writes.size)

        editor.load()
        assertNull(editor.view.value.draft)
        assertNull(editor.view.value.issue)
        assertFalse(editor.view.value.needsRead)
        assertEquals(1, port.writes.size)
        assertEquals(1, port.entries.count { it.text == "typed" })
        assertEquals(port.entries, scheduled.last())
    }

    @Test fun aWriteThatDidNotHappenLeavesTheDraftForAnExplicitSave() = runBlocking {
        val port = FakePort(1L, start)
        port.writeAnswer = { LocalUiaBookResult.Unavailable }
        val editor = editor(port)
        editor.load()
        editor.begin(LocalUiaBookKind.Note, "typed")
        editor.save()
        port.writeAnswer = null
        editor.load()
        assertEquals("typed", editor.view.value.draft?.text)
        assertNull(editor.view.value.issue)
        assertEquals(1, port.writes.size)
        editor.save()
        assertEquals("typed", port.entries.last().text)
    }

    @Test fun aSecondActionDuringARunningSaveIsIgnored() = runBlocking {
        val release = CompletableDeferred<Unit>()
        val port = FakePort(1L, start)
        port.writeAnswer = {
            release.await()
            port.commit(it.entries)
        }
        val editor = editor(port)
        editor.load()
        editor.begin(LocalUiaBookKind.Note, "typed")
        val running = launch(start = CoroutineStart.UNDISPATCHED) { editor.save() }
        assertTrue(editor.view.value.busy)
        editor.save()
        editor.load()
        editor.type("late")
        editor.discard()
        assertEquals("typed", editor.view.value.draft?.text)
        release.complete(Unit)
        running.join()
        assertEquals(1, port.writes.size)
        assertEquals(1, port.reads)
        assertEquals("typed", port.entries.last().text)
        assertFalse(editor.view.value.busy)
    }

    @Test fun leavingTheRoomDuringASaveStillReconcilesTheReminders() = runBlocking {
        val release = CompletableDeferred<Unit>()
        val port = FakePort(1L, start)
        port.writeAnswer = {
            release.await()
            port.commit(it.entries)
        }
        val editor = editor(port)
        editor.load()
        editor.begin(LocalUiaBookKind.Note, "typed")
        val running = launch(start = CoroutineStart.UNDISPATCHED) { editor.save() }
        running.cancel()
        release.complete(Unit)
        running.join()
        assertEquals("typed", port.entries.last().text)
        assertEquals(2, scheduled.size)
        assertEquals(port.entries, scheduled.last())
    }

    @Test fun doneClearsExactlyTheShownReminderOnce() = runBlocking {
        val port = FakePort(1L, start)
        val editor = editor(port)
        editor.load()
        assertFalse(editor.done(id(2), 4_999L))
        assertFalse(editor.done(id(1), 5_000L))
        assertTrue(port.writes.isEmpty())
        assertTrue(editor.done(id(2), 5_000L))
        assertFalse(editor.done(id(2), 5_000L))
        assertEquals(1, port.writes.size)
        assertEquals(listOf(start[0], note(2, "two"), start[2]), port.entries)
    }

    @Test fun deleteAndDoneWaitWhileADraftIsOpen() = runBlocking {
        val port = FakePort(1L, start)
        val editor = editor(port)
        editor.load()
        editor.begin(LocalUiaBookKind.Memory, "typed")
        assertFalse(editor.delete(id(1)))
        assertFalse(editor.done(id(2), 5_000L))
        assertTrue(port.writes.isEmpty())
        assertEquals("typed", editor.view.value.draft?.text)
    }

    @Test fun onlyNotesTakeAReminderAndOversizedInputIsRefusedWhole() = runBlocking {
        val editor = editor(FakePort(1L, start))
        editor.begin(LocalUiaBookKind.Memory, "before the first read")
        assertNull(editor.view.value.draft)
        editor.load()
        editor.begin(LocalUiaBookKind.Memory, "a".repeat(16 * 1024))
        editor.remind(9_000L)
        editor.type("b".repeat(16 * 1024 + 1))
        assertNull(editor.view.value.draft?.remindAtMs)
        assertEquals("a".repeat(16 * 1024), editor.view.value.draft?.text)
    }

    @Test fun aFailedReconcileReportsFutureRemindersAsRoomOnly() = runBlocking {
        val port = FakePort(1L, listOf(note(1, "past", 900L), note(2, "future", 5_000L), note(3, "plain")))
        val editor = LocalUiaBookEditor({ port }, { id(9) }, { 1_000L }, { throw IllegalStateException("fixture") })
        editor.load()
        assertEquals(setOf(id(2)), editor.view.value.roomOnly)
    }

    @Test fun textIsMeasuredInStrictUtf8() {
        assertEquals(6, localUiaBookBytes("äöü"))
        assertEquals(4, localUiaBookBytes("\uD83D\uDE00"))
        assertNull(localUiaBookBytes("a\uD83D"))
        assertNull(localUiaBookBytes("\uDE00a"))
        assertEquals(10, localUiaMemoryBytes(listOf(memory(1, "äöü"), note(2, "not counted"), memory(3, "\uD83D\uDE00"))))
        assertTrue(localUiaBookFits(listOf(memory(1, "ä".repeat(2048)))))
        assertFalse(localUiaBookFits(listOf(memory(1, "ä".repeat(2048) + "a"))))
    }

    @Test fun debugOutputContainsNoText() = runBlocking {
        val editor = editor(FakePort(1L, listOf(memory(1, "secret saved"))))
        editor.load()
        editor.begin(LocalUiaBookKind.Note, "secret typed")
        val view = editor.view.value
        assertFalse(view.toString().contains("secret"))
        assertFalse(view.draft.toString().contains("secret"))
    }

    @Test fun aChosenDayIsTheSameCalendarDayInEveryZone() {
        val day = Instant.parse("2026-03-10T00:00:00Z").toEpochMilli()
        fun at(zone: String) = Instant.ofEpochMilli(localUiaReminderTime(day, 9, 30, ZoneId.of(zone))).toString()
        assertEquals("2026-03-10T09:30:00Z", at("UTC"))
        assertEquals("2026-03-10T08:30:00Z", at("Europe/Berlin"))
        assertEquals("2026-03-10T16:30:00Z", at("America/Los_Angeles"))
        assertEquals("2026-03-09T19:30:00Z", at("Pacific/Kiritimati"))
    }
}
