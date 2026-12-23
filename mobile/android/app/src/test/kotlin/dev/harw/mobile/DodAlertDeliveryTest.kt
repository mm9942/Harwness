package dev.harw.mobile

import java.util.UUID
import kotlinx.coroutines.CancellationException
import org.junit.After
import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertThrows
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileDodCursor
import uniffi.harw_mobile_ffi.MobileDodDispatchEvent
import uniffi.harw_mobile_ffi.MobileDodFeedPage
import uniffi.harw_mobile_ffi.MobileDodFeedRequest
import uniffi.harw_mobile_ffi.MobileDodFinding
import uniffi.harw_mobile_ffi.MobileDodInbox
import uniffi.harw_mobile_ffi.MobileDodJournal

class DodAlertDeliveryTest {
    private val source = DodSourceScope("profile", "phone")
    private val scope = DodAlertScope(source, 1, 10uL)
    private val checkpoint = DodCheckpointScope("first", source)
    private val delivery = DodAlertDelivery(scope, checkpoint)
    private val handoffs = mutableListOf<Pair<Int, Boolean>>()

    private val critical = MobileDodFinding(
        "one", "rule", "critical", 1L, "summary", "producer", 1uL, false, null, "sensor", "a".repeat(64),
    )
    private val high = critical.copy(id = "two", severity = "high", sequence = 2uL, recordDigest = "b".repeat(64))
    private val groups = listOf(
        MobileDodDispatchEvent(1uL, 2L, "grouped", "one", null, null, 9uL, null, "critical"),
        MobileDodDispatchEvent(2uL, 2L, "grouped", "two", null, null, 9uL, null, "high"),
    )
    private val journal = MobileDodJournal(2u, 2uL, 2uL, false, false, groups)
    private val inbox = MobileDodInbox(
        "epoch", true, false, 0uL, 0u, 0u, 0u, 12L, emptyList(), emptyList(),
        journal, null, false, null, null, null, emptyList(),
    )

    @After
    fun retireGlobalSession() {
        startDodAlertDelivery(scope, null).retire()
    }

    private fun submit(
        key: String, elapsed: Long, kind: DodNotificationKind = DodNotificationKind.High,
        additional: Int = 0, visit: UUID = UUID.randomUUID(), atUnix: Long = elapsed / 1_000L,
        session: DodAlertDelivery = delivery, result: () -> Boolean = { true },
    ): Boolean = session.submit(kind, visit, key, elapsed, atUnix, additional) { slot, silent ->
        handoffs += slot to silent
        result()
    }

    private fun rows(session: DodAlertDelivery = delivery) = session.window().forScope(scope, checkpoint)

    @Test
    fun slotsAreDistinctAndFitTheNavigationRegistry() {
        val slots = DodNotificationKind.entries.flatMap { it.deliveryIds() }
        assertEquals(slots.size, slots.toSet().size)
        assertTrue(slots.size <= 16)
        assertEquals(8, DodNotificationKind.High.deliveryIds().size)
    }

    @Test
    fun aBurstStaysVisibleButOnlyItsFirstThreeWarningsMakeSound() {
        for ((index, key) in listOf("a", "b", "c", "d", "e").withIndex()) assertTrue(submit(key, index * 1_000L))
        assertEquals(listOf(1101 to false, 1111 to false, 1112 to false, 1113 to true, 1114 to true), handoffs)
        assertEquals(
            List(2) { DodDeliveryStatus.Coalesced } + List(3) { DodDeliveryStatus.Submitted },
            rows().map { it.status },
        )
        assertEquals(listOf(2, 1, 0, 0, 0), rows().map { it.repetitions })
        assertTrue(submit("f", 60_000L))
        assertFalse(handoffs.last().second)
        assertEquals(DodDeliveryStatus.Submitted, rows().first().status)
        assertEquals(0, rows().first().repetitions)
    }

    @Test
    fun aRepeatedIncidentUpdatesItsSlotQuietlyUntilTheWindowEnds() {
        assertTrue(submit("a", 0L, additional = 4))
        assertTrue(submit("a", 1_000L))
        assertEquals(listOf(5, 4), rows().map { it.repetitions })
        assertTrue(submit("a", 60_000L))
        assertEquals(listOf(1101 to false, 1101 to true, 1101 to false), handoffs)
        assertEquals(DodDeliveryStatus.Submitted, rows().first().status)
    }

    @Test
    fun aNinthIncidentReplacesTheLeastRecentlyUpdatedOne() {
        for (index in 0 until 8) assertTrue(submit("key-$index", index * 1_000L))
        assertEquals(DodNotificationKind.High.deliveryIds(), handoffs.map { it.first })
        assertTrue(submit("key-0", 8_000L))
        assertEquals(1101, handoffs.last().first)
        assertTrue(submit("key-8", 9_000L))
        assertEquals(1111, handoffs.last().first)
    }

    @Test
    fun refusalsAreRecordedAndNeverQuietTheNextWarning() {
        val refusals = listOf<Pair<DodDeliveryStatus, () -> Boolean>>(
            DodDeliveryStatus.Blocked to { false },
            DodDeliveryStatus.Blocked to { throw SecurityException() },
            DodDeliveryStatus.Failed to { throw IllegalStateException() },
        )
        for ((status, result) in refusals) {
            val session = DodAlertDelivery(scope, checkpoint)
            repeat(3) { assertFalse(submit("refused-$it", it * 1_000L, session = session, result = result)) }
            assertEquals(List(3) { status }, rows(session).map { it.status })
            assertTrue(submit("next", 3_000L, session = session))
            assertFalse(handoffs.last().second)
            assertEquals(DodDeliveryStatus.Submitted, rows(session).first().status)
        }
    }

    @Test
    fun cancellationPropagatesWithoutAHistoryRow() {
        assertThrows(CancellationException::class.java) {
            submit("a", 0L) { throw CancellationException("stopped") }
        }
        assertTrue(rows().isEmpty())
    }

    @Test
    fun aQuestionRefusedOnEveryPollKeepsOneRowWhileOtherRefusalsStayDistinct() {
        assertTrue(submit("high", 0L))
        for (poll in 1L..40L) {
            assertFalse(submit("question", poll * 15_000L, DodNotificationKind.Question, atUnix = poll) { false })
        }
        assertEquals(listOf(DodNotificationKind.Question, DodNotificationKind.High), rows().map { it.kind })
        assertEquals(DodDeliveryStatus.Blocked, rows().first().status)
        assertEquals(40L, rows().first().atUnix)
        assertFalse(submit("other", 610_000L, DodNotificationKind.Question) { false })
        assertEquals(3, rows().size)
        repeat(2) { assertFalse(submit("refused", 620_000L + it) { false }) }
        assertEquals(5, rows().size)
        assertEquals(List(2) { DodNotificationKind.High }, rows().take(2).map { it.kind })
    }

    @Test
    fun historyIsBoundedAndNewestFirst() {
        for (index in 0L until 40L) assertTrue(submit("key-$index", index * 60_000L, atUnix = index))
        assertEquals((39L downTo 8L).toList(), rows().map { it.atUnix })
    }

    @Test
    fun onlyAnUnlockedVisitOfThisScopeIsRecordedOnce() {
        val visit = UUID.randomUUID()
        val refused = UUID.randomUUID()
        assertTrue(submit("a", 0L, visit = visit))
        assertFalse(submit("b", 1_000L, visit = refused) { false })
        delivery.opened(scope, visit, false, 5L)
        delivery.opened(scope.copy(link = 11uL), visit, true, 5L)
        delivery.opened(scope, UUID.randomUUID(), true, 5L)
        delivery.opened(scope, refused, true, 5L)
        assertTrue(rows().all { it.openedAtUnix == null })
        delivery.opened(scope, visit, true, 6L)
        delivery.opened(scope, visit, true, 7L)
        assertEquals(listOf(null, 6L), rows().map { it.openedAtUnix })
    }

    @Test
    fun historyBelongsToOneProfileAndLink() {
        val unbound = DodAlertDelivery(scope, null)
        assertFalse(submit("a", 0L, session = unbound))
        assertTrue(handoffs.isEmpty())
        assertTrue(rows(unbound).isEmpty())
        assertTrue(submit("a", 0L))
        assertEquals(1, rows().size)
        assertTrue(delivery.window().forScope(scope, checkpoint.copy(profileId = "second")).isEmpty())
        assertTrue(delivery.window().forScope(scope.copy(link = 11uL), checkpoint).isEmpty())
    }

    @Test
    fun aNewSessionRetiresTheOldOneAndRetirementClearsThePublishedHistory() {
        fun published() = dodAlertDelivery.value.forScope(scope, checkpoint)
        val first = startDodAlertDelivery(scope, checkpoint)
        assertTrue(submit("a", 0L, session = first))
        assertEquals(1, published().size)
        val second = startDodAlertDelivery(scope, checkpoint)
        assertTrue(published().isEmpty())
        assertFalse(submit("b", 1_000L, session = first))
        assertTrue(published().isEmpty())
        assertTrue(submit("c", 2_000L, session = second))
        assertEquals(1, published().size)
        second.retire()
        assertTrue(published().isEmpty())
        assertFalse(submit("d", 3_000L, session = second))
    }

    @Test
    fun oneCurrentIncidentBecomesOneAlertForItsMostUrgentFinding() {
        val batch = dodPriorityBatches(listOf(critical, high), inbox).single()
        assertEquals(critical, batch.finding)
        assertEquals(1, batch.additional)
    }

    @Test
    fun uncertainMembershipNeverMergesFindings() {
        val ambiguous = groups + groups[1].copy(sequence = 3uL, incidentId = 10uL)
        for (uncertain in listOf(
            null, inbox.copy(sourceCurrent = false), inbox.copy(coverageGap = true),
            inbox.copy(journal = journal.copy(gap = true)),
            inbox.copy(journal = journal.copy(rows = ambiguous)),
        )) {
            val batches = dodPriorityBatches(listOf(critical, high), uncertain)
            assertEquals(listOf(critical, high), batches.map { it.finding })
            assertEquals(listOf(0, 0), batches.map { it.additional })
        }
    }

    @Test
    fun aPageRaisesAtMostTwoAlertsAndCountsTheRest() {
        val third = high.copy(id = "three", sequence = 3uL)
        val batches = dodPriorityBatches(listOf(critical, high, third), null)
        assertEquals(listOf(critical, third), batches.map { it.finding })
        assertEquals(listOf(1, 0), batches.map { it.additional })
    }

    @Test
    fun onlyAddressablePriorityFindingsAlert() {
        val medium = critical.copy(severity = "medium")
        assertTrue(dodPriorityBatches(listOf(
            critical.copy(severity = "low"), critical.copy(instance = null), critical.copy(sequence = null), medium,
        ), null).isEmpty())
        val hidden = medium.copy(scopeObfuscated = true)
        assertEquals(hidden, dodPriorityBatches(listOf(hidden), null).single().finding)
    }

    @Test
    fun onlyPlainMediumRowsOfAnAcceptedPageAreGrouped() {
        val medium = critical.copy(id = "three", severity = "medium", sequence = 3uL)
        val newer = medium.copy(id = "four", sequence = 4uL)
        val after = MobileDodCursor("producer", 0uL)
        val next = MobileDodCursor("producer", 4uL)
        val page = MobileDodFeedPage(false, false, next, listOf(
            critical, high, medium, medium.copy(scopeObfuscated = true), medium.copy(severity = "low"),
            medium.copy(instance = null), medium.copy(sequence = null), newer,
        ))
        val request = MobileDodFeedRequest(after)
        assertEquals(listOf(medium, newer), dodMediumFindings(page, request, next))
        assertEquals(listOf(medium, newer), dodMediumFindings(page, MobileDodFeedRequest(null), next))
        assertTrue(dodMediumFindings(null, request, next).isEmpty())
        assertTrue(dodMediumFindings(page, null, next).isEmpty())
        assertTrue(dodMediumFindings(page, request, after).isEmpty())
        assertTrue(dodMediumFindings(page, request, null).isEmpty())
        assertTrue(dodMediumFindings(page.copy(gap = true), request, next).isEmpty())
        assertTrue(dodMediumFindings(page.copy(next = after), request, after).isEmpty())
    }

    @Test
    fun theGroupedCountGrowsOnlyWhileItsNotificationIsShown() {
        assertEquals(3, dodGroupedTotal(0, 3, false))
        assertEquals(5, dodGroupedTotal(3, 2, true))
        assertEquals(2, dodGroupedTotal(5, 2, false))
        assertEquals(Int.MAX_VALUE, dodGroupedTotal(Int.MAX_VALUE, 2, true))
    }

    @Test
    fun mediumUpdatesShareOneSlotAndNeverQuietAPriorityAlert() {
        repeat(5) { assertTrue(submit("medium", it * 1_000L, DodNotificationKind.Medium)) }
        assertEquals(setOf(DodNotificationKind.Medium.id), handoffs.map { it.first }.toSet())
        assertTrue(submit("a", 5_000L))
        assertEquals(DodNotificationKind.High.id to false, handoffs.last())
    }

    @Test
    fun mediumRowsLeaveTheFullHistoryBeforeAnyOtherAlert() {
        val visit = UUID.randomUUID()
        assertTrue(submit("a", 0L, visit = visit))
        for (poll in 1L..40L) assertTrue(submit("medium", poll * 15_000L, DodNotificationKind.Medium))
        assertEquals(32, rows().size)
        assertEquals(DodNotificationKind.High, rows().last().kind)
        delivery.opened(scope, visit, true, 700L)
        assertEquals(700L, rows().last().openedAtUnix)
    }
}
