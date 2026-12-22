package dev.harw.mobile

import kotlinx.coroutines.CancellationException
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobilePersonalUiaHistoryPage
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessage
import uniffi.harw_mobile_ffi.MobilePersonalUiaMessageRole

class PersonalUiaHistoryPartsTest {
    private val slot = Any()
    private val assistant = MobilePersonalUiaMessageRole.ASSISTANT
    private val user = MobilePersonalUiaMessageRole.USER

    private fun message(text: String, continuation: String?, role: MobilePersonalUiaMessageRole = assistant) =
        MobilePersonalUiaMessage(role, text, continuation != null, continuation)

    private fun view(
        vararg messages: MobilePersonalUiaMessage,
        interactive: Boolean = false,
        permit: PersonalUiaComposerPermit? = null,
    ) = PersonalUiaHistoryView(MobilePersonalUiaHistoryPage(messages.toList(), true), interactive, permit, slot)

    @Test
    fun onlyACompleteVisibleItemCarriesItsOwnLocalNoteSelector() {
        val complete = message("whole", null).copy(noteSelector = "local")
        assertEquals("local", view(complete).rows.single().noteSelector())
        assertNull(view(complete.copy(truncated = true)).rows.single().noteSelector())
        assertNull(view(complete.copy(text = "  ")).rows.single().noteSelector())
        assertNull(view(complete.copy(text = "unsafe\u202e")).rows.single().noteSelector())
        val partial = view(message("first", "next").copy(noteSelector = "local")).rows.single()
        assertNull(partial.noteSelector())
        partial.finish(complete)
        assertNull(partial.noteSelector())
    }

    @Test
    fun partsRetainOriginalRecordedTimeAndLegacyRowsHaveNoSyntheticTime() {
        val recorded = "2026-03-20T14:12:34.123456789Z"
        val first = message("first", "next").copy(recordedAt = recorded)
        val row = view(first).rows.single()
        row.finish(message("last", null).copy(recordedAt = recorded))
        assertEquals(recorded, row.recordedAt)
        assertEquals(recorded, row.section.message.recordedAt)
        val mismatch = view(first).rows.single()
        mismatch.finish(message("different", null))
        assertTrue(mismatch.failed)
        assertNull(view(message("legacy", null)).rows.single().recordedAt)
    }

    @Test
    fun reopeningAfterExportRequiresTheLastPairOnTheSameFreshWritablePage() {
        val question = message("read this", null, user)
        val reply = message("answer", "next-part")
        val fresh = PersonalUiaComposerPermit()
        val page = view(question, reply, interactive = true, permit = fresh)
        assertEquals("read this", page.verifiedCycleRequest(slot) { it == "read this" })
        assertNull(page.verifiedCycleRequest(slot) { false })
        assertNull(page.verifiedCycleRequest(Any()) { error("another selection") })
        assertNull(view(question, reply).verifiedCycleRequest(slot) { error("read-only") })
        assertNull(view(question, reply, question, interactive = true, permit = fresh)
            .verifiedCycleRequest(slot) { error("later user message") })
        assertNull(view(message("part", "next", user), reply, interactive = true, permit = fresh)
            .verifiedCycleRequest(slot) { error("incomplete original") })
        fresh.invalidate()
        assertNull(page.verifiedCycleRequest(slot) { error("retired") })
    }

    @Test
    fun aProactiveMessageIsNeverPairedAsAUserWorkRequest() {
        val question = message("read this", null, user)
        val opening = message("opening", "next").copy(assistantInitiated = true)
        val page = view(question, opening, interactive = true, permit = PersonalUiaComposerPermit())
        assertTrue(page.rows.last().assistantInitiated)
        assertNull(page.verifiedCycleRequest(slot) { throw AssertionError("wrong origin") })
        page.rows.last().finish(message("another origin", null))
        assertTrue(page.rows.last().failed)
    }

    @Test
    fun manualPageChangesRetainOnlyUnsentTextInTheSameSlot() {
        val proof = PersonalUiaComposerPermit().apply { draft = "unsent" }
        val page = view(message("reply", null), interactive = true, permit = proof)
        assertNull(page.draftForReload(Any()))
        val saved = requireNotNull(page.draftForReload(slot))
        val fresh = PersonalUiaComposerPermit()
        saved.restore(Any(), fresh)
        assertEquals("", fresh.draft)
        saved.restore(slot, fresh)
        assertEquals("unsent", fresh.draft)
        assertTrue(proof.consume())
        assertNull(page.draftForReload(slot))
    }

    @Test
    fun onlyAClippedMessageWithALiveIdentifierAllowsReadingOn() {
        val page = view(
            MobilePersonalUiaMessage(assistant, "complete", false, "unexpected"),
            MobilePersonalUiaMessage(assistant, "old server", true, null),
            MobilePersonalUiaMessage(user, "missing", true, " "),
            message("first", "a"),
        )
        for (row in page.rows.take(3)) assertFalse(page.request(row, row.section, 0, 300))
        assertNull(page.rows[0].notice)
        assertEquals(R.string.personal_uia_history_partial_with_older, page.rows[1].notice)
        val first = page.rows.last()
        assertEquals(R.string.personal_uia_history_more_available, first.notice)
        assertTrue(page.request(first, first.section, 0, 300))
    }

    @Test
    fun eachTapReadsOneSectionWithoutMovingThePageOrConsumingTheSendPermit() = runBlocking {
        val permit = PersonalUiaComposerPermit()
        val page = view(message("first", "a"), message("other", "b", user), interactive = true, permit = permit)
        val (row, other) = page.rows
        val first = row.section
        val untouched = other.section
        val calls = mutableListOf<String>()
        assertTrue(page.request(row, first, 0, 300))
        val read = requireNotNull(page.pending)
        page.close()
        assertSame(row, page.opened)
        assertFalse(page.request(row, first, 400, 300))
        assertFalse(page.request(other, untouched, 400, 300))
        page.load(read, { true }) { token, interactive ->
            assertTrue(interactive)
            calls += token
            page.load(read, { true }) { _, _ -> throw AssertionError("concurrent read") }
            message("second", "c")
        }
        page.load(read, { true }) { _, _ -> throw AssertionError("replayed read") }
        val second = row.section
        assertEquals("second", second.message.text)
        assertEquals(2, second.number)
        assertFalse(page.request(row, second, 150, 300))
        assertFalse(page.request(row, first, 500, 300))
        page.close()
        page.openLatest(row, second, 600)
        assertSame(row, page.opened)
        assertNull(page.pending)
        assertFalse(page.request(row, second, 700, 300))
        assertTrue(page.request(row, second, 1000, 300))
        page.load(requireNotNull(page.pending), { true }) { token, interactive ->
            assertTrue(interactive)
            calls += token
            message("last", null)
        }
        assertEquals(listOf("a", "c"), calls)
        assertEquals("last", row.section.message.text)
        assertEquals(3, row.section.number)
        assertFalse(page.request(row, row.section, 1500, 300))
        assertEquals("first", row.text)
        assertSame(untouched, other.section)
        assertTrue(page.hasOlder)
        assertSame(permit, page.permit)
        assertFalse(permit.used)
    }

    @Test
    fun aReadOnlyPageCannotAdoptAnotherPageOrAnAnswerAfterSwitchingProfiles() = runBlocking {
        val first = message("original", "a", user)
        val old = view(first)
        val fresh = view(first)
        val row = old.rows.single()
        assertFalse(fresh.request(row, row.section, 0, 300))
        assertTrue(old.request(row, row.section, 0, 300))
        val read = requireNotNull(old.pending)
        var selected = slot
        old.load(read, { old.selected(selected) }) { token, interactive ->
            assertFalse(interactive)
            assertEquals("a", token)
            selected = Any()
            message("belongs to the old profile", null, user)
        }
        assertTrue(row.failed)
        assertEquals("original", row.section.message.text)
        assertNull(row.section.message.continuation)
        assertNull(old.opened)
        assertNull(fresh.opened)
        assertNull(fresh.pending)
        assertNull(fresh.permit)
        assertTrue(fresh.request(fresh.rows.single(), fresh.rows.single().section, 500, 300))
        fresh.load(requireNotNull(fresh.pending), { false }) { _, _ -> throw AssertionError("stale dispatch") }
        assertTrue(fresh.rows.single().failed)
    }

    @Test
    fun aReadOnlyUserMessageStopsAtTheFinalSectionAndCanBeReadAgainLocally() = runBlocking {
        val page = view(message("first", "a", user))
        val row = page.rows.single()
        assertTrue(page.request(row, row.section, 0, 300))
        page.load(requireNotNull(page.pending), { true }) { token, interactive ->
            assertFalse(interactive)
            assertEquals("a", token)
            message("last", null, user)
        }
        page.close()
        page.openLatest(row, row.section, 500)
        assertSame(row, page.opened)
        assertNull(page.pending)
        assertEquals(user, row.role)
        assertEquals("last", row.section.message.text)
        assertFalse(page.request(row, row.section, 1000, 300))
        assertTrue(page.hasOlder)
        assertNull(page.permit)
    }

    @Test
    fun aLostCarrierExpiresTheWholePageButKeepsReadTextAndOnlyTheSameSelectionsDraft() = runBlocking {
        val proof = PersonalUiaComposerPermit().apply { draft = "unsent draft" }
        val page = view(message("first", "a"), message("second", "b", user), interactive = true, permit = proof)
        val (read, failing) = page.rows
        assertTrue(page.request(read, read.section, 0, 300))
        page.load(requireNotNull(page.pending), { true }) { _, _ -> message("already read", "c") }
        val previous = read.section
        page.close()
        assertNull(page.retainedDraft(slot))
        assertTrue(page.request(failing, failing.section, 500, 300))
        page.load(requireNotNull(page.pending), { true }) { _, _ -> throw IllegalStateException() }
        assertTrue(page.expired)
        assertFalse(page.hasOlder)
        assertTrue(page.rows.all { it.section.message.continuation == null })
        assertEquals(R.string.personal_uia_history_expired, read.notice)
        assertTrue(failing.failed)
        page.close()
        page.openLatest(read, read.section, 1000)
        assertSame(read, page.opened)
        assertEquals("already read", read.section.message.text)
        assertEquals(2, read.section.number)
        assertFalse(page.request(read, previous, 1500, 300))
        assertFalse(page.request(read, read.section, 1500, 300))
        assertNull(page.pending)

        assertFalse(proof.consume())
        assertNull(page.retainedDraft(Any()))
        val saved = requireNotNull(page.retainedDraft(slot))
        val fresh = PersonalUiaComposerPermit()
        saved.restore(Any(), fresh)
        assertEquals("", fresh.draft)
        saved.restore(slot, fresh)
        assertEquals("unsent draft", fresh.draft)
        assertFalse(fresh.used)
        assertFalse(fresh.invalidated)
    }

    @Test
    fun invalidResponsesAndCancellationCannotReplayOrReplaceTheOriginalMessage() = runBlocking {
        for (answer in listOf(
            message("other role", null, user),
            message("reused token", "a"),
            message("⚓".repeat(5462), null),
            null,
        )) {
            val page = view(message("first", "a"))
            val row = page.rows.single()
            assertTrue(page.request(row, row.section, 0, 300))
            val read = requireNotNull(page.pending)
            try {
                page.load(read, { true }) { _, _ -> answer ?: throw CancellationException() }
                assertTrue(answer != null)
            } catch (_: CancellationException) {
                assertNull(answer)
            }
            assertTrue(row.failed)
            assertTrue(page.expired)
            assertFalse(page.hasOlder)
            assertNull(page.pending)
            assertEquals("first", row.text)
            assertNull(row.section.message.continuation)
            assertFalse(page.request(row, row.section, 500, 300))
            page.load(read, { true }) { _, _ -> throw AssertionError("spent token") }
        }
    }
}
