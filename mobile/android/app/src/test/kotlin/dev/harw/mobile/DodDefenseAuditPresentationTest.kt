package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileDodDefenseAction
import uniffi.harw_mobile_ffi.MobileDodDefenseAudit
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditRow
import uniffi.harw_mobile_ffi.MobileDodDefenseAuditState
import uniffi.harw_mobile_ffi.MobileDodDefenseOutcome

class DodDefenseAuditPresentationTest {
    private val rows = listOf(
        MobileDodDefenseAuditRow("fixture-01", 10L, MobileDodDefenseAction.FREEZE, MobileDodDefenseOutcome.OBSERVED_FROZEN),
        MobileDodDefenseAuditRow("fixture-02", 20L, MobileDodDefenseAction.THAW, MobileDodDefenseOutcome.RECORDED_FAILURE),
    )
    private val audit = MobileDodDefenseAudit(30L, false, rows)

    private fun view(
        state: MobileDodDefenseAuditState = MobileDodDefenseAuditState.VERIFIED,
        history: MobileDodDefenseAudit? = audit,
        asOfUnix: Long = 30L,
        elapsedMillis: Long = 0L,
    ) = dodDefenseAuditView(state, history, asOfUnix, elapsedMillis)

    @Test
    fun verifiedDataKeepsEachRowAndItsExactOutcome() {
        assertEquals(rows, view().history?.rows)
        val empty = audit.copy(truncated = true, rows = emptyList())
        assertEquals(empty, view(history = empty).history)
    }

    @Test
    fun partialHistoryKeepsRecordedAndUnresolvedOutcomesDistinct() {
        val partial = audit.copy(truncated = true, rows = listOf(
            rows[0].copy(outcome = MobileDodDefenseOutcome.RECORDED_EXECUTION),
            rows[1].copy(outcome = MobileDodDefenseOutcome.RETIRED_UNRESOLVED),
        ))
        assertEquals(partial, view(history = partial).history)
    }

    @Test
    fun staleMissingAndInvalidDataCannotShowAuditDetails() {
        for (state in MobileDodDefenseAuditState.entries.filter { it != MobileDodDefenseAuditState.VERIFIED }) {
            assertEquals(DodDefenseAuditView(state), view(state))
        }
        val invalid = DodDefenseAuditView(MobileDodDefenseAuditState.INVALID)
        assertEquals(invalid, view(history = null))
        assertEquals(invalid, view(asOfUnix = 29L))
        assertEquals(invalid, view(elapsedMillis = -1L))
    }

    @Test
    fun busyRefreshAndResumeCannotRestartThePublicationWindow() {
        val almostExpired = view(asOfUnix = 59L)
        assertEquals(1_001L, almostExpired.expiresInMillis)
        assertEquals(audit, view(asOfUnix = 59L, elapsedMillis = 1_000L).history)
        val stale = DodDefenseAuditView(MobileDodDefenseAuditState.STALE)
        assertEquals(stale, view(asOfUnix = 59L, elapsedMillis = 1_001L))
        assertEquals(stale, view(elapsedMillis = 90_000L))
        assertEquals(stale, view(asOfUnix = 61L))
        assertNull(view(asOfUnix = 60L, elapsedMillis = 1L).history)
    }
}
