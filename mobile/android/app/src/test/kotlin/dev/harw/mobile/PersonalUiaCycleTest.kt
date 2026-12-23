package dev.harw.mobile

import java.time.Instant
import kotlinx.coroutines.CompletableDeferred
import kotlinx.coroutines.CoroutineStart
import kotlinx.coroutines.awaitCancellation
import kotlinx.coroutines.launch
import kotlinx.coroutines.runBlocking
import org.junit.Assert.assertArrayEquals
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertSame
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobilePersonalUiaCycleStartResult

class PersonalUiaCycleTest {
    private val sender = Any()
    private val previous = Any()
    private val activity = Any()
    private val text = "  Prüfe die beiden Ziele.\nNur lesen. 👋  "
    private var now = Instant.parse("2026-05-01T10:00:00Z")
    private val discarded = mutableListOf<String>()
    private val review = PersonalUiaCycleReview<Any, Any>(sender, text, { discarded.add(it) }, { now })

    private fun offer(id: String = "one") = PersonalUiaCycleOffer(
        id, activity, byteArrayOf(5, 6), 2u, 3u, 4000uL,
        "2026-05-01T10:05:00Z", "2026-05-01T10:15:00Z", "2026-05-01T10:02:00Z",
    )

    @Test
    fun onlyTheSameConfirmedSenderOwnsTheExactLocalRequestAndReviewNeverStartsIt() = runBlocking {
        assertTrue(review.owns(sender))
        assertFalse(review.owns(Any()))
        assertFalse(review.owns(null))
        assertEquals(text, review.request)
        review.preview(previous, { false }) { error("stale visit") }
        assertNull(review.offer)
        val first = offer()
        review.preview(previous, { true }) { first }
        assertSame(first, review.offer)
        assertTrue(review.reviewing(previous))
        assertFalse(review.reviewing(Any()))
        assertNull(review.selected)
        assertTrue(review.busy)
        review.preview(previous, { true }) { error("no overlapping preview") }
        review.dismiss(first)
        assertEquals(listOf("one"), discarded)
        assertArrayEquals(ByteArray(2), first.document)
        val second = offer("two")
        review.preview(previous, { true }) { second }
        review.start(first, { true }, { _, _ -> error("stale review") }, { error("stale start") })
        assertSame(second, review.offer)
        review.close()
        assertNull(review.request)
        assertNull(review.offer)
        assertFalse(review.available)
        assertEquals(listOf("one", "two"), discarded)
    }

    @Test
    fun aLostReplyRetainsTheSavedSelectorAndNoTapReplaysAdmission() = runBlocking {
        val value = offer()
        review.preview(previous, { true }) { value }
        var active: Any = previous
        val order = mutableListOf<String>()
        val pending = CompletableDeferred<MobilePersonalUiaCycleStartResult>()
        val attempt = launch(start = CoroutineStart.UNDISPATCHED) {
            review.start(value, { active === it }, { reference, bytes ->
                assertSame(activity, reference)
                assertArrayEquals(byteArrayOf(5, 6), bytes)
                active = reference
                order += "saved"
                true
            }, { id ->
                assertSame(activity, review.selected)
                assertNull(review.request)
                order += id
                pending.await()
            })
        }
        assertEquals(listOf("saved", "one"), order)
        review.start(value, { true }, { _, _ -> error("double tap") }, { error("double tap") })
        pending.completeExceptionally(IllegalStateException("lost acknowledgement"))
        attempt.join()
        assertSame(activity, review.selected)
        assertNull(review.offer)
        assertEquals(R.string.personal_uia_cycle_unknown, review.notice)
        assertFalse(review.available)
        assertFalse(review.busy)
        review.preview(activity, { true }) { error("only status remains") }
        review.start(value, { true }, { _, _ -> error("no replay") }, { error("no replay") })
        assertEquals(listOf("saved", "one"), order)
    }

    @Test
    fun explicitAdmissionShowsOnlyTheReportedResultAndNeverImpliesCompletion() = runBlocking {
        for ((result, notice) in listOf(
            MobilePersonalUiaCycleStartResult.ADMITTED to R.string.personal_uia_cycle_admitted,
            MobilePersonalUiaCycleStartResult.ALREADY_ADMITTED to R.string.personal_uia_cycle_already,
            MobilePersonalUiaCycleStartResult.OUTCOME_UNKNOWN to R.string.personal_uia_cycle_unknown,
        )) {
            val state = PersonalUiaCycleReview<Any, Any>(sender, text, {}, { now })
            val value = offer()
            state.preview(null, { true }) { value }
            state.start(value, { true }, { _, _ -> true }, { result })
            assertEquals(notice, state.notice)
            assertFalse(state.available)
            assertSame(activity, state.selected)
        }
    }

    @Test
    fun aChangedSelectionOrExpiredPreviewDuringSavePreventsAdmission() = runBlocking {
        val value = offer()
        var admitted = 0
        val unexpected: suspend (String) -> MobilePersonalUiaCycleStartResult = {
            admitted++
            MobilePersonalUiaCycleStartResult.ADMITTED
        }
        review.preview(previous, { true }) { value }
        review.start(value, { true }, { _, _ -> false }, unexpected)
        assertEquals(R.string.personal_uia_cycle_save_failed, review.notice)
        assertNull(review.selected)
        val changed = offer("changed")
        review.preview(previous, { true }) { changed }
        review.start(changed, { it === previous }, { _, _ -> true }, unexpected)
        assertNull(review.selected)
        val expired = offer("expired")
        review.preview(previous, { true }) { expired }
        review.start(expired, { true }, { _, _ ->
            now = Instant.parse(expired.validUntil)
            true
        }, unexpected)
        assertEquals(R.string.personal_uia_cycle_expired, review.notice)
        assertEquals(0, admitted)
        assertEquals(listOf("one", "changed", "expired"), discarded)
        review.preview(previous, { true }) { offer("late") }
        assertNull(review.offer)
        assertEquals("late", discarded.last())
    }

    @Test
    fun aStaleOrUnsupportedCarrierDoesNotCreateAnActionablePreview() = runBlocking {
        review.preview(previous, { true }) { throw IllegalStateException("unsupported") }
        assertNull(review.offer)
        assertEquals(R.string.personal_uia_cycle_unavailable, review.notice)
        var current = true
        review.preview(previous, { current }) {
            current = false
            offer()
        }
        assertNull(review.offer)
        assertEquals(listOf("one"), discarded)
    }

    @Test
    fun rotationDuringSaveCancelsTheOperationAndErasesTheLocalRequest() = runBlocking {
        val value = offer()
        review.preview(previous, { true }) { value }
        val saving = launch(start = CoroutineStart.UNDISPATCHED) {
            review.start(value, { true }, { _, _ -> awaitCancellation() }, { error("cancelled start") })
        }
        review.close()
        saving.join()
        assertTrue(saving.isCancelled)
        assertNull(review.request)
        assertNull(review.offer)
        assertFalse(review.available)
        assertFalse(review.busy)
        assertEquals(listOf("one"), discarded)
    }
}
