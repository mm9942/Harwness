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

    @Test
    fun verifiedDataKeepsEachRowAndItsExactOutcome() {
        assertEquals(rows, verifiedDodDefenseAudit(MobileDodDefenseAuditState.VERIFIED, audit)?.rows)
        val empty = audit.copy(truncated = true, rows = emptyList())
        assertEquals(empty, verifiedDodDefenseAudit(MobileDodDefenseAuditState.VERIFIED, empty))
    }

    @Test
    fun staleMissingAndInvalidDataCannotShowAuditDetails() {
        for (state in MobileDodDefenseAuditState.entries.filter { it != MobileDodDefenseAuditState.VERIFIED }) {
            assertNull(verifiedDodDefenseAudit(state, audit))
        }
        assertNull(verifiedDodDefenseAudit(MobileDodDefenseAuditState.VERIFIED, null))
    }
}
