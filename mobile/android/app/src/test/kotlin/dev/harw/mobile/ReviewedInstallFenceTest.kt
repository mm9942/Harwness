package dev.harw.mobile

import org.junit.Assert.*
import org.junit.Test

class ReviewedInstallFenceTest {
    private val initial = InstalledAppObservation(10123, "example.browser", "ab".repeat(32), 10L, 20L)

    @Test fun exactObservedInstallationCanRemainCurrent() {
        val fence = ReviewedInstallFence(initial)
        assertTrue(fence.accepts(initial.copy()))
        assertTrue(fence.accepts(initial.copy()))
    }

    @Test fun sameSignerReinstallOrUpdateCannotInheritReview() {
        for (replacement in listOf(initial.copy(installedAt = 30L, updatedAt = 30L),
            initial.copy(updatedAt = 30L), initial.copy(uid = 10124),
            initial.copy(packageName = "example.other"), initial.copy(signer = "cd".repeat(32)))) {
            val fence = ReviewedInstallFence(initial)
            assertFalse(fence.accepts(replacement))
            assertFalse(fence.accepts(initial))
        }
    }

    @Test fun missingOrExplicitlyRetiredObservationCannotReopen() {
        val removed = ReviewedInstallFence(initial)
        assertFalse(removed.accepts(null))
        assertFalse(removed.accepts(initial))
        val closed = ReviewedInstallFence(initial)
        closed.retire()
        assertFalse(closed.accepts(initial))
    }
}
