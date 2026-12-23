package dev.harw.mobile

import org.junit.Assert.assertEquals
import org.junit.Assert.assertNull
import org.junit.Test
import uniffi.harw_mobile_ffi.MobileProjectMemoryBadge
import uniffi.harw_mobile_ffi.MobileProjectMemoryState

class ProjectMemoryLearnedInTest {
    @Test
    fun onlyANamedProjectIsShown() {
        val ordinary = MobileProjectMemoryBadge(MobileProjectMemoryState.ORDINARY)
        assertNull(projectMemoryLearnedIn(null))
        assertNull(projectMemoryLearnedIn(ordinary))
        assertNull(projectMemoryLearnedIn(ordinary.copy(learnedIn = " ")))
        assertEquals("Garden", projectMemoryLearnedIn(ordinary.copy(learnedIn = "Garden")))
    }
}
