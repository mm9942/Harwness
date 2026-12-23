package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertFalse
import org.junit.Assert.assertNull
import org.junit.Assert.assertTrue
import org.junit.Test
import uniffi.harw_mobile_ffi.ServerProfile

class DodMultiNodeOverviewTest {
    private fun source(id: String) = DodOverviewSource(
        ServerProfile(1u, "Same label", "127.0.0.1:7410", "node-$id", id.repeat(3904), onion = "$id.onion"),
    )

    private fun admitted(
        scope: String, until: Long = 1_000L, current: () -> Boolean = { true }, release: () -> Unit = {},
    ) = DodOverviewRow.Admitted(
        scope, 1uL, 10L, until, null, null, null, 2u, emptyList(), DodOverviewLease(current, release),
    )

    @Test
    fun disallowAliasPinsAndMoreThanThreeConcurrentProfiles() {
        val a = source("a")
        val b = source("b")
        assertFalse(distinctDodSources(emptyList()))
        assertTrue(distinctDodSources(listOf(a, b, source("c"))))
        assertFalse(distinctDodSources(listOf(a, b, source("c"), source("d"))))
        for (replacement in listOf(
            b.profile.copy(serverNodeId = a.node),
            b.profile.copy(serverPublicKeyHex = a.profile.serverPublicKeyHex.uppercase()),
            b.profile.copy(onion = a.profile.onion),
            b.profile.copy(onion = null),
        )) assertFalse(distinctDodSources(listOf(a, DodOverviewSource(replacement))))
    }

    @Test
    fun liveResultsExpireIndependentlyAndUnreachableRowsStayVisible() {
        val a = source("a")
        val b = source("b")
        val c = source("c")
        val batch = DodOverviewBatch(DodOverviewRequest(listOf(a, b, c), assignmentsOnly = true))
        var closed = 0
        batch.accept(a, admitted("owner-and-tenant", until = 200L, release = { closed++ }), 10L)
        batch.accept(b, DodOverviewRow.Problem(DodOverviewIssue.Offline), 10L)
        assertFalse(batch.complete)
        batch.accept(c, admitted("owner-and-tenant", until = 300L, release = { closed++ }), 100L)
        assertTrue(batch.complete)
        assertEquals(2, batch.currentCount)
        assertEquals(50L, batch.age(150L))
        batch.age(200L)
        assertEquals(1, closed)
        assertEquals(1, batch.currentCount)
        assertEquals(DodOverviewIssue.Stale, (batch[a] as DodOverviewRow.Problem).issue)
        assertEquals(DodOverviewIssue.Offline, (batch[b] as DodOverviewRow.Problem).issue)
        batch.clear()
        batch.clear()
        assertEquals(2, closed)
    }

    @Test
    fun mixedOwnerOrTenantInvalidatesEveryPositiveResultButNeverAnExplicitDenial() {
        val a = source("a")
        val b = source("b")
        val c = source("c")
        val batch = DodOverviewBatch(DodOverviewRequest(listOf(a, b, c), assignmentsOnly = false))
        var closed = 0
        batch.accept(a, admitted("owner-one", release = { closed++ }), 50L)
        batch.accept(b, DodOverviewRow.Problem(DodOverviewIssue.Denied), 60L)
        batch.accept(c, admitted("owner-two", release = { closed++ }), 70L)
        assertEquals(2, closed)
        assertEquals(0, batch.currentCount)
        assertEquals(DodOverviewIssue.Denied, (batch[b] as DodOverviewRow.Problem).issue)
        assertEquals(DodOverviewIssue.Unverified, (batch[a] as DodOverviewRow.Problem).issue)
        batch.accept(a, admitted("owner-one", release = { closed++ }), 100L)
        assertEquals(3, closed)
        assertEquals(0, batch.currentCount)
    }

    @Test
    fun exactLeaseAndSourceInstanceMustSurviveTheWholeDisplay() {
        val a = source("a")
        val batch = DodOverviewBatch(DodOverviewRequest(listOf(a), false))
        var valid = true
        var closed = 0
        batch.accept(source("a"), admitted("scope", release = { closed++ }), 1L)
        assertFalse(batch.complete)
        batch.accept(a, admitted("scope", current = { valid }, release = { closed++ }), 5L)
        assertEquals(1, batch.currentCount)
        valid = false
        batch.age(6L)
        assertEquals(0, batch.currentCount)
        assertEquals(2, closed)
    }

    @Test
    fun transitHealthAndNativeFreshnessAlwaysUseTheShortestBudget() {
        assertEquals(30_500L, dodOverviewBudget(90_000uL, 500uL, 35_000L, 1_000L))
        assertEquals(1_005L, dodOverviewBudget(30_000uL, 500uL, 5L, 1_000L))
        assertNull(dodOverviewBudget(5_000uL, 5_000uL, 35_000L, 1_000L))
        assertNull(dodOverviewBudget(30_000uL, ULong.MAX_VALUE, 35_000L, 1_000L))
        assertNull(dodOverviewBudget(30_000uL, 500uL, 5L, Long.MAX_VALUE))
    }

    @Test
    fun sensorCountsKeepUnknownMissingAndAbsentApart() {
        val complete = DodSensorInventory(5, 5, emptyList())
        assertNull(dodSourceCounts(null, null))
        assertNull(dodSourceCounts(null, DodSensorInventory(1, 0, listOf("cpu"))))
        val quiet = DodReportedSensors(3, 6, false, notPresent = 2, notConfigured = 1)
        assertEquals(DodSensorCounts(3, 0, 1, 2), dodSourceCounts(quiet, complete))
        assertEquals(DodSensorCounts(3, 0, 1, 2), dodSourceCounts(quiet, null))
        val faulty = quiet.copy(reported = 7)
        assertEquals(DodSensorCounts(3, 1, 1, 2), dodSourceCounts(faulty, complete))
        assertEquals(
            DodSensorCounts(3, 2, 1, 2), dodSourceCounts(faulty, DodSensorInventory(6, 5, listOf("cpu"))),
        )
    }
}
