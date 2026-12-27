package dev.harw.mobile

import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.cancelAndJoin
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import org.junit.Assert.*
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileDeviceMemorySelector
import uniffi.harw_mobile_ffi.MobileLocalMemoryPage
import uniffi.harw_mobile_ffi.MobileLocalReviewSource
import uniffi.harw_mobile_ffi.MobileTemporaryChatDestination
import uniffi.harw_mobile_ffi.MobileTemporaryChatReply
import uniffi.harw_mobile_ffi.TemporaryChatInterface
import uniffi.harw_mobile_ffi.TemporaryChatObserver
import uniffi.harw_mobile_ffi.UiaModelChoice

class LocalMemoryReviewTest {
    private class Visit {
        var online = true
        var model = LocalReviewModel("route/model", false, "approved")
        var destination = MobileTemporaryChatDestination(
            false, "route/model", "route", "model", "https://example.test", "binding", null,
        )
        var batch = LocalMemoryBatch(listOf("I prefer tea.", "I speak German."), 4, 2, 0, false)
        var sends = 0
        var ends = 0
        var wait = false
        var cut = false
        var prompt = "I prefer tea. I speak German."
        var answer = "[1]"
        val started = CompletableDeferred<Unit>()
        val review = LocalMemoryReview(
            current = { online },
            readModel = { model },
            collect = { batch },
            open = { selection, approved ->
                check(selection == model.selection)
                assertTrue(batch.matches(approved))
                object : TemporaryChatInterface, AutoCloseable {
                    var ended = false
                    override fun destination() = destination
                    override suspend fun send(
                        text: String, memories: List<MobileDeviceMemorySelector>, confirmedDestination: String?,
                        observer: TemporaryChatObserver,
                    ): MobileTemporaryChatReply {
                        assertEquals(destination.binding, confirmedDestination)
                        assertTrue(memories.isEmpty())
                        assertEquals(prompt, text)
                        sends++
                        started.complete(Unit)
                        if (wait) awaitCancellation()
                        return MobileTemporaryChatReply(answer, cut, 0u)
                    }
                    override fun stop() = Unit
                    override fun end() { ended = true }
                    override fun close() { check(ended); ends++ }
                }
            },
            promptFor = { it.joinToString(" ") },
            selectedIndexes = { _, answer -> when (answer) {
                "[0]" -> listOf(0u)
                "[1]" -> listOf(1u)
                else -> null
            } },
        )
    }

    @Test fun previewIsReadOnlyAndConfirmationIsOneShot() = runBlocking {
        val visit = Visit()
        val approved = visit.review.preview()
        assertEquals(0, visit.sends)
        assertEquals("https://example.test", approved.destination.origin)
        assertEquals(listOf("I speak German."), visit.review.confirm(approved))
        assertTrue(runCatching { visit.review.confirm(approved) }.exceptionOrNull() is ReviewChanged)
        assertEquals(1, visit.sends)
        assertEquals(2, visit.ends)
    }

    @Test fun staleUnlockHostRouteOrOptOutPreventsDispatch() = runBlocking {
        val changes = listOf<Visit.() -> Unit>(
            { online = false },
            { model = LocalReviewModel("route/model", false, "new approval") },
            { destination = destination.copy(binding = "changed") },
            { batch = LocalMemoryBatch(listOf("I prefer tea."), 3, 3, 0, false) },
            { batch = LocalMemoryBatch(batch.excerpts, 4, 2, 0, false, "changed") },
            { batch = LocalMemoryBatch(batch.excerpts, 4, 2, 0, false, sources = listOf(MobileLocalReviewSource("ordinary", "changed"))) },
        )
        for (change in changes) {
            val visit = Visit()
            val approved = visit.review.preview()
            visit.change()
            assertTrue(runCatching { visit.review.confirm(approved) }.exceptionOrNull() is ReviewChanged)
            assertEquals(0, visit.sends)
        }
    }

    @Test fun cancellationAndPartialResultsCloseTheNativeChatWithoutRetrying() = runBlocking {
        val visit = Visit().apply { wait = true }
        val pending = visit.review.preview()
        val job = launch { visit.review.confirm(pending) }
        visit.started.await()
        job.cancelAndJoin()
        assertEquals(2, visit.ends)
        assertTrue(runCatching { visit.review.confirm(pending) }.exceptionOrNull() is ReviewChanged)
        assertEquals(1, visit.sends)
        val partial = Visit().apply { cut = true }
        val preview = partial.review.preview()
        assertTrue(runCatching { partial.review.confirm(preview) }.exceptionOrNull() is ReviewInvalidAnswer)
        assertEquals(2, partial.ends)
    }

    private val book = LocalUiaBookResult.Book(5, listOf(
        LocalUiaBookEntry("1".padStart(32, '0'), LocalUiaBookKind.Memory, "I prefer tea.", 1, null),
        LocalUiaBookEntry("2".padStart(32, '0'), LocalUiaBookKind.Note, "I like chess.", 2, null),
    ))

    private fun page(vararg texts: String) =
        MobileLocalMemoryPage(1u, 0u, texts.toList(), null, false, emptyList(), false, null, emptyList())

    @Test fun reviewUsesOnlyTheCheckedExcerptsAndRemapsAnswerIndexes() = runBlocking {
        val visit = Visit()
        val preview = visit.review.preview()
        assertTrue(runCatching { visit.review.confirm(preview, emptySet()) }.exceptionOrNull() is ReviewChanged)
        assertEquals(0, visit.sends)
        visit.prompt = "I speak German."
        visit.answer = "[0]"
        assertEquals(listOf(visit.prompt), visit.review.confirm(preview, setOf(1)))
        assertEquals(1, visit.sends)
    }

    @Test fun wholeRoomOptOutDiscardsAllEarlierSegmentsAndKeepsOrdinaryChatsIndependent() {
        val collector = LocalMemoryCollector(book)
        collector.add(page("I like tea."))
        collector.add(page("I prefer trains."), countChats = false)
        collector.excludeRoom()
        val witness = MobileLocalReviewSource("ordinary", "unchanged")
        val ordinary = page("I speak Spanish.").copy(revision = "original", existingKeys = listOf("i prefer tea"))
        assertThrows(ReviewChanged::class.java) { collector.add(ordinary) }
        collector.add(ordinary.copy(sources = listOf(witness)))
        val result = collector.finish { true }
        assertEquals(listOf("I speak Spanish."), result.excerpts)
        assertEquals(1, result.existing)
        assertEquals(1L, result.skipped)
        assertEquals(1L, result.scanned)
        assertEquals("original", result.revision)
        assertEquals(listOf(witness), result.sources)
        assertThrows(ReviewChanged::class.java) { collector.add(page().copy(revision = "changed")) }
    }

    @Test fun earlierRoomPartsCountOnceAndNotesNeverFilterMemories() {
        val collector = LocalMemoryCollector(book)
        collector.add(page("I prefer tea.", "I like chess."))
        collector.add(page("I like chess!", "I speak Spanish."), countChats = false)
        collector.add(page("I PREFER TEA", "I like chess"))
        val batch = collector.finish { true }
        assertEquals(listOf("I like chess.", "I speak Spanish."), batch.excerpts)
        assertEquals(1, batch.existing)
        assertEquals(2L, batch.scanned)
        assertFalse(batch.limited)
        assertFalse(batch.toString().contains("chess"))
    }

    @Test fun modelLimitDoesNotStopChatTraversalAndApprovalDependsOnExactExcerpts() {
        val collector = LocalMemoryCollector(book)
        repeat(70) { collector.add(page("I work on item $it.")) }
        collector.add(page().copy(scanned = 0u, skipped = 5u))
        val batch = collector.finish { true }
        assertEquals(24, batch.excerpts.size)
        assertEquals(70L, batch.scanned)
        assertEquals(5L, batch.skipped)
        assertTrue(batch.limited)
        assertFalse(batch.matches(LocalMemoryBatch(batch.excerpts.reversed(), 70L, 5L, 0, true)))
        assertFalse(batch.matches(LocalMemoryBatch(batch.excerpts, 69L, 6L, 0, true)))
        assertTrue(batch.matches(LocalMemoryBatch(batch.excerpts.toList(), 70L, 5L, 0, true)))
        val fitted = collector.finish { it.size <= 9 }
        assertEquals(batch.excerpts.take(9), fitted.excerpts)
        assertTrue(fitted.limited)
    }

    @Test fun noApprovalOrChangedDestinationNeverFallsBackToAnotherModel() {
        val api = UiaModelChoice("route/model", false, "example", "approved", true, null)
        val choice = requireNotNull(localUiaModelState(api, "other").reviewModel())
        val place = MobileTemporaryChatDestination(false, "route/model", "route", "model",
            "https://example.test", "binding", null)
        assertTrue(choice.accepts(place))
        assertFalse(choice.accepts(place.copy(binding = "")))
        assertFalse(choice.accepts(place.copy(persona = "unexpected")))
        assertFalse(choice.accepts(place.copy(onDevice = true)))
        assertFalse(choice.accepts(place.copy(selection = "fallback/model")))
        assertNull(localUiaModelState(api.copy(approved = false), "other").reviewModel())
        assertNull(localUiaModelState(api.copy(destination = ""), "other").reviewModel())
        assertNull(localUiaModelState(null, null).reviewModel())
        assertEquals("local-gguf/current", localUiaModelState(null, "current").reviewModel()?.selection)
        assertFalse(choice.sameAs(requireNotNull(localUiaModelState(api.copy(destination = "changed"), null).reviewModel())))
    }

    @Test fun earlierLargeChatLeavesRoomForEligibleChatsOnLaterPages() {
        val collector = LocalMemoryCollector(book)
        collector.add(page(*Array(24) { "I prefer tea blend $it." }))
        collector.add(page("I work as a designer."))
        collector.add(page("I speak Italian."))
        val batch = collector.finish { true }
        assertEquals(24, batch.excerpts.size)
        assertTrue(batch.limited)
        assertEquals(
            listOf("I prefer tea blend 0.", "I work as a designer.", "I speak Italian."),
            batch.excerpts.take(3),
        )
    }
}
